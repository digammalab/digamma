#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about;
mod djvu_engine;
mod djvu_ocr;
mod doc_identity;
mod document_engine;
mod document_reader;
mod document_session;
mod document_version;
mod document_worker;
mod edit_availability;
mod edit_state;
mod edit_ui;
mod file_actions;
mod win_path;
mod worker_documents;
use document_reader::PageSize;
mod format;
mod formula_tex;
use format::DocumentFormat;
mod context_menu;
mod inspector;
mod instance;
mod library;
mod local_image;
mod margins;
mod markdown;
mod navigation;
mod ocr;
mod ocr_store;
mod ocr_ui;
mod outline_from_text;
mod outline_state;
mod page_layout;
mod page_ops;
mod page_output;
mod panic_log;
mod pdf_engine;
mod raster_cache;
mod reading_runtime;
mod reading_session;
mod recovery;
mod recovery_ui;
mod render_quality;
mod review_authors;
mod search;
mod search_state;
mod settings;
mod settings_runtime;
mod settings_ui;
mod shortcuts;
mod snapshot_store;
mod split_view;
mod tab_manager;
mod text_selection;
mod thumbnails;
mod ui_layout;
use document_session::DocumentSession;
use page_layout::PageLayout;
use render_quality::{RasterRequest, RasterViewport, matches, preview_size, target_size};
use rfd::FileDialog;
use slint::winit_030::{
    EventResult, WinitWindowAccessor,
    winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent},
};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tab_manager::TabManager;

slint::include_modules!();

use document_worker::{RenderViewport, WorkerRequest, WorkerResponse};

fn is_document_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["pdf", "djvu", "djv", "md", "markdown"]
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
}

fn blank_row(index: usize, size: Option<PageSize>) -> PdfPageRow {
    let PageSize { width, height } = size.unwrap_or(PageSize {
        width: 595.0,
        height: 842.0,
    });
    PdfPageRow {
        number: i32::try_from(index + 1).unwrap_or(i32::MAX),
        width_pt: width,
        height_pt: height,
        bitmap: Image::default(),
        loaded: false,
        error: Default::default(),
        raster_width: 0,
        raster_height: 0,
        highlights: Default::default(),
        selection: Default::default(),
        thumbnail: Image::default(),
        thumbnail_loaded: false,
        thumbnail_error: Default::default(),
    }
}

fn request_page(state: &mut DocumentSession, index: usize, sender: &mpsc::Sender<WorkerRequest>) {
    let Some(key) = state.key() else {
        return;
    };
    let Some(row) = state
        .pages
        .row_data(index)
        .filter(|row| row.error.is_empty())
    else {
        return;
    };
    let Some(target) = state
        .raster_targets
        .get(&index)
        .copied()
        .or_else(|| target_size(row.width_pt, row.height_pt, 1.0))
    else {
        return;
    };
    if state
        .failed_rasters
        .get(&index)
        .is_some_and(|failed| *failed != target)
    {
        state.failed_rasters.remove(&index);
    }
    if row.loaded && matches(row.raster_width as u32, row.raster_height as u32, target) {
        return;
    }
    if let Some(pending) = state.pending.get(&index) {
        if pending.preview || pending.size == target {
            return;
        }
        state.pending.remove(&index);
    }
    let preview = !row.loaded;
    if !preview
        && (state.quality_ready_at.is_some_and(|at| Instant::now() < at)
            || state.failed_rasters.get(&index) == Some(&target))
    {
        return;
    }
    state.next_raster_serial = state.next_raster_serial.wrapping_add(1);
    let request = RasterRequest {
        serial: state.next_raster_serial,
        size: if preview {
            preview_size(target)
        } else {
            target
        },
        preview,
    };
    state.pending.insert(index, request);
    let _ = sender.send(WorkerRequest::Render {
        smooth_scan: !state.original_scan && state.format == Some(DocumentFormat::Djvu),
        index,
        key,
        request,
    });
}

fn finish_pending(state: &mut DocumentSession, index: usize, request: RasterRequest) -> bool {
    if state.pending.get(&index) != Some(&request) {
        return false;
    }
    state.pending.remove(&index);
    true
}

fn record_render_failure(
    state: &mut DocumentSession,
    index: usize,
    request: RasterRequest,
    message: &str,
) {
    if !finish_pending(state, index, request) {
        return;
    }
    if !request.preview && state.pages.row_data(index).is_some_and(|row| row.loaded) {
        state.failed_rasters.insert(index, request.size);
    } else {
        record_page_error(state, index, message);
    }
}

fn record_page_error(state: &mut DocumentSession, index: usize, message: &str) {
    state.pending.remove(&index);
    if let Some(row) = state.pages.row_data(index) {
        state.pages.set_row_data(
            index,
            PdfPageRow {
                bitmap: Image::default(),
                loaded: false,
                error: message.into(),
                ..row
            },
        );
    }
}

fn clear_raster(pages: &ModelRc<PdfPageRow>, index: usize) {
    if let Some(row) = pages.row_data(index) {
        pages.set_row_data(
            index,
            PdfPageRow {
                bitmap: Image::default(),
                loaded: false,
                error: Default::default(),
                ..row
            },
        );
    }
}

fn clear_thumbnail(pages: &ModelRc<PdfPageRow>, index: usize) {
    if let Some(row) = pages.row_data(index) {
        pages.set_row_data(
            index,
            PdfPageRow {
                thumbnail: Image::default(),
                thumbnail_loaded: false,
                thumbnail_error: Default::default(),
                ..row
            },
        );
    }
}

fn suspend_thumbnails(ui: &AppWindow, state: &mut DocumentSession) {
    if !state.thumbnails.restore_scroll {
        state.thumbnails.scroll_top = (-ui.get_thumbnail_scroll_y()).max(0.0);
    }
    for page in state.thumbnails.suspend() {
        clear_thumbnail(&state.pages, page);
    }
}

fn update_thumbnails(
    state: &mut DocumentSession,
    ui: &AppWindow,
    sender: &mpsc::Sender<WorkerRequest>,
    mailbox: &thumbnails::Mailbox,
) {
    let Some(key) = state.key() else {
        return;
    };
    if state.count == 0
        || state.open_error.is_some()
        || !state.thumbnails.open
        || !ui.get_navigation_visible()
        || ui.get_recent_open()
        || state.outline.showing
    {
        return;
    }
    let height = ui.get_thumbnail_view_height();
    if !height.is_finite() || height <= 0.0 {
        return;
    }
    let mut top = if std::mem::take(&mut state.thumbnails.restore_scroll) {
        state.thumbnails.scroll_top
    } else {
        (-ui.get_thumbnail_scroll_y()).max(0.0)
    };
    if state.current_page > 0 && state.thumbnails.last_current != state.current_page {
        top = thumbnails::reveal_top(
            state.thumbnails.slot(state.current_page - 1),
            top,
            height,
            state.count,
        );
        state.thumbnails.last_current = state.current_page;
    }
    top = top.clamp(
        0.0,
        (state.count as f32 * thumbnails::ROW_HEIGHT - height).max(0.0),
    );
    if ui.get_thumbnail_scroll_y() != -top {
        ui.set_thumbnail_scroll_y(-top);
    }
    state.thumbnails.scroll_top = top;
    let view = thumbnails::visible_range(top, height, state.count);
    for page in state.thumbnails.set_view(view.clone()) {
        clear_thumbnail(&state.pages, page);
    }
    ui.set_thumbnail_first_visible(view.start as i32);
    ui.set_thumbnail_visible_count(view.len() as i32);
    // Main-page previews and their refinements take priority over the sidebar.
    if state.thumbnails.is_pending()
        || !state.pending.is_empty()
        || state.visible.clone().any(|i| {
            state
                .pages
                .row_data(i)
                .is_some_and(|row| !row.loaded && row.error.is_empty())
        })
    {
        return;
    }
    let first = ((top / thumbnails::ROW_HEIGHT).floor() as usize)
        .clamp(view.start, view.end.saturating_sub(1));
    for slot in (first..view.end).chain(view.start..first) {
        let index = state.thumbnails.source_page(slot);
        let Some(row) = state.pages.row_data(index) else {
            continue;
        };
        let Some(size) =
            thumbnails::target_size(row.width_pt, row.height_pt, ui.window().scale_factor())
        else {
            continue;
        };
        if state.thumbnails.cached(index, size) {
            continue;
        }
        if let Some((ticket, cancelled)) = state.thumbnails.request(index, size) {
            let wake = mailbox.submit(thumbnails::Work {
                key,
                ticket,
                cancelled,
            });
            if wake
                && sender.send(WorkerRequest::WakeThumbnail).is_err()
                && state.thumbnails.fail(ticket)
            {
                state.pages.set_row_data(
                    index,
                    PdfPageRow {
                        thumbnail_error: "Поток чтения недоступен".into(),
                        ..row
                    },
                );
            }
            break;
        }
    }
}

fn suspend_outline(ui: &AppWindow, state: &mut DocumentSession) {
    if state.outline.showing && !state.outline.restore_scroll {
        state.outline.scroll_top = (-ui.get_outline_scroll_y()).max(0.0);
    }
    state.outline.suspend();
}

fn set_navigation(ui: &AppWindow, state: &mut DocumentSession, outline: bool, open: bool) {
    ui.invoke_cancel_thumbnail_drag();
    if state.outline.showing {
        suspend_outline(ui, state);
    } else {
        suspend_thumbnails(ui, state);
    }
    state.outline.showing = outline;
    state.thumbnails.open = open;
    ui.set_thumbnail_visible_count(0);
    ui.set_outline_rows(ModelRc::default());
    ui.set_outline_mode(outline);
    ui.set_thumbnails_open(open);
    state.outline.dirty = true;
    state.outline.restore_scroll = true;
    if open && outline {
        ui.set_outline_scroll_y(-state.outline.scroll_top);
    } else if open {
        ui.set_thumbnail_scroll_y(-state.thumbnails.scroll_top);
    }
    if open {
        state.prefer_navigation = true;
        fit_side_panels(ui, state);
    }
}

fn fit_side_panels(ui: &AppWindow, session: &mut DocumentSession) {
    if session.count == 0 {
        return;
    }
    // Recheck after a resize or pinning the library, not just when the
    // second pane opens. Even a single inspector can crowd out the book.
    let minimum = if ui.get_split() {
        180.0
    } else if ui.get_compare_index() >= 0 {
        150.0
    } else {
        0.0
    };
    if minimum > 0.0 && ui.get_viewer_width() < minimum {
        if session.inspector.open {
            let comments = session.inspector.comments;
            set_inspector(ui, session, false, comments);
        }
        if ui.get_navigation_pinned() && ui.get_viewer_width() < minimum {
            let outline = session.outline.showing;
            set_navigation(ui, session, outline, false);
        }
        return;
    }
    match ui_layout::collapse(
        ui.get_viewer_width(),
        ui.get_navigation_pinned(),
        session.inspector.open,
        session.prefer_navigation,
    ) {
        Some(ui_layout::Collapse::Navigation) => {
            let outline = session.outline.showing;
            set_navigation(ui, session, outline, false);
        }
        Some(ui_layout::Collapse::Inspector) => {
            let comments = session.inspector.comments;
            set_inspector(ui, session, false, comments);
        }
        None => {}
    }
}

fn update_outline(
    state: &mut DocumentSession,
    ui: &AppWindow,
    sender: &mpsc::Sender<WorkerRequest>,
) {
    let Some(key) = state.key() else {
        return;
    };
    if state.count == 0
        || state.open_error.is_some()
        || !state.thumbnails.open
        || !ui.get_navigation_visible()
        || ui.get_recent_open()
        || !state.outline.showing
    {
        return;
    }
    if let Some((revision, cancelled)) = state.outline.request()
        && sender
            .send(WorkerRequest::Outline {
                key,
                revision,
                cancelled,
            })
            .is_err()
    {
        state
            .outline
            .accept(revision, Err("Поток чтения недоступен".into()));
    }
    ui.set_outline_total_rows(state.outline.visible.len() as i32);
    ui.set_outline_status(state.outline.status().into());
    // Slint can initially report a zero visible-height for a newly shown empty
    // ScrollView. Seed its bounded rows from the document viewport so loading
    // does not depend on a later sidebar resize/layout notification.
    let reported_height = ui.get_outline_view_height();
    let height = if reported_height.is_finite() && reported_height > 0.0 {
        reported_height
    } else {
        ui.get_viewer_height().max(outline_state::ROW_HEIGHT)
    };
    let top = if std::mem::take(&mut state.outline.restore_scroll) {
        state.outline.scroll_top
    } else {
        (-ui.get_outline_scroll_y()).max(0.0)
    };
    let top = top.clamp(
        0.0,
        (state.outline.visible.len() as f32 * outline_state::ROW_HEIGHT - height).max(0.0),
    );
    state.outline.scroll_top = top;
    if ui.get_outline_scroll_y() != -top {
        ui.set_outline_scroll_y(-top);
    }
    let range = state.outline.range(top, height);
    if range != state.outline.displayed || state.outline.dirty {
        let outline = &mut state.outline;
        let rows = outline.visible[range.clone()]
            .iter()
            .map(|&id| {
                let node = &outline.data.nodes[id];
                OutlineRow {
                    node_id: id as i32,
                    title: node.title.as_str().into(),
                    indent: outline.depth[id].min(6) as f32 * 12.0,
                    has_children: outline.has_children[id],
                    expanded: outline.expanded.contains(&id),
                    page_label: node
                        .page
                        .map(|page| (page + 1).to_string())
                        .unwrap_or_default()
                        .into(),
                    selected: outline.selected == Some(id),
                }
            })
            .collect::<Vec<_>>();
        ui.set_outline_first_visible(range.start as i32);
        ui.set_outline_total_rows(outline.visible.len() as i32);
        ui.set_outline_rows(ModelRc::new(VecModel::from(rows)));
        ui.set_outline_status(outline.status().into());
        outline.displayed = range;
        outline.dirty = false;
    }
}

fn suspend_inspector(ui: &AppWindow, session: &mut DocumentSession) {
    let state = &mut session.inspector;
    if state.open && !state.restore {
        state.shell_scroll = (-ui.get_inspector_scroll_y()).max(0.0);
        if state.comments {
            state.comment_scroll = (-ui.get_comment_scroll_y()).max(0.0);
            if state.visible_selection().is_some() {
                state.detail_scroll = (-ui.get_detail_scroll_y()).max(0.0);
            }
        } else {
            state.property_scroll = (-ui.get_property_scroll_y()).max(0.0);
        }
    }
    state.suspend();
}

fn set_inspector(ui: &AppWindow, session: &mut DocumentSession, open: bool, comments: bool) {
    suspend_inspector(ui, session);
    if session.inspector.comments != comments {
        session.inspector.shell_scroll = 0.0;
    }
    if session.inspector.open != open || session.inspector.comments != comments {
        ui.set_author_filter_slot(!ui.get_author_filter_slot());
    }
    session.inspector.open = open;
    session.inspector.comments = comments;
    session.inspector.notice = None;
    ui.set_inspector_open(open);
    ui.set_author_filter_has_focus(false);
    ui.set_inspector_comments(comments);
    ui.set_property_rows(ModelRc::default());
    ui.set_comment_rows(ModelRc::default());
    ui.set_comment_count(0);
    if open {
        session.prefer_navigation = false;
        fit_side_panels(ui, session);
    }
}

fn property_pairs(session: &DocumentSession) -> Vec<(String, String)> {
    let mut rows = vec![
        (
            "Имя файла".into(),
            session
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "Путь".into(),
            inspector::display_path(&session.resolved_path),
        ),
        (
            "Формат".into(),
            if session.format == Some(DocumentFormat::Djvu) {
                "DjVu"
            } else {
                "PDF"
            }
            .into(),
        ),
        ("Исходный файл".into(), "Открыт без записи".into()),
        ("Страниц".into(), session.count.to_string()),
        (
            "Размер документа".into(),
            inspector::file_size(
                session
                    .inspector
                    .properties
                    .value
                    .as_ref()
                    .and_then(|m| m.file_bytes),
            ),
        ),
    ];
    if let Some(page) = session
        .current_page
        .checked_sub(1)
        .and_then(|index| session.pages.row_data(index))
    {
        rows.push((
            format!("Размер страницы {}", session.current_page),
            format!("{:.1} × {:.1} пт", page.width_pt, page.height_pt),
        ));
    }
    if let Some(metadata) = &session.inspector.properties.value {
        rows.extend(metadata.fields.iter().map(|(label, value)| {
            (
                label.to_string(),
                if value.is_empty() {
                    "Не указано".into()
                } else if label.ends_with("(PDF)") {
                    inspector::pdf_date(value)
                } else {
                    value.clone()
                },
            )
        }));
    }
    rows
}

fn reviewer_color(name: &str) -> slint::Color {
    slint_color(reviewer_rgb(name))
}
fn reviewer_rgb(name: &str) -> u32 {
    if let Some(index) = library::author(name) {
        let [r, g, b] = context_menu::COLORS[index];
        u32::from_be_bytes([0, r, g, b])
    } else {
        review_authors::color(name)
    }
}

fn slint_color(rgb: u32) -> slint::Color {
    slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn update_inspector(
    session: &mut DocumentSession,
    ui: &AppWindow,
    sender: &mpsc::Sender<WorkerRequest>,
) {
    let Some(key) = session.key() else {
        return;
    };
    let margins = ui.get_margins_visible();
    let comments = session.inspector.open && session.inspector.comments;
    if (!session.inspector.open && !margins) || session.count == 0 || session.open_error.is_some() {
        return;
    }
    let pdf = session.format == Some(DocumentFormat::Pdf);
    if session.inspector.open
        && !session.inspector.comments
        && let Some((revision, cancelled)) = session.inspector.properties.request()
        && sender
            .send(WorkerRequest::Properties {
                key,
                revision,
                path: session.resolved_path.clone(),
                cancelled,
            })
            .is_err()
    {
        session
            .inspector
            .properties
            .accept(revision, Err("Поток чтения недоступен".into()));
        session.inspector.dirty = true;
    }
    if pdf
        && (comments || margins)
        && session.pending.is_empty()
        && let Some(request) = session.inspector.scan.request(session.count)
    {
        let revision = request.revision;
        if sender
            .send(WorkerRequest::Comments { key, request })
            .is_err()
        {
            session.inspector.scan.accept(
                revision,
                session.count,
                Err("Поток чтения недоступен".into()),
            );
        }
        session.inspector.dirty = true;
    }
    if pdf && (comments || margins) {
        let state = &mut session.inspector;
        state.dirty |= state.review.sync(&state.scan.records);
        state.restore_selection();
    }
    if margins {
        margins::sync(ui, session);
    }
    if !session.inspector.open {
        return;
    }
    if !session.inspector.comments {
        if session.inspector.dirty || session.inspector.displayed_page != session.current_page {
            let pairs = property_pairs(session);
            let mut y = 0.0;
            let rows = pairs
                .into_iter()
                .map(|(label, value)| {
                    let mut preview = value.chars().take(200).collect::<String>();
                    if value.chars().nth(200).is_some() {
                        preview.push('…');
                    }
                    let height =
                        40.0 + 17.0 * preview.chars().count().div_ceil(32).clamp(1, 7) as f32;
                    let row = PropertyRow {
                        label: label.into(),
                        value: preview.into(),
                        y,
                        height,
                    };
                    y += height;
                    row
                })
                .collect::<Vec<_>>();
            ui.set_property_content_height(y);
            ui.set_property_rows(ModelRc::new(VecModel::from(rows)));
            session.inspector.displayed_page = session.current_page;
        }
        if session.inspector.restore {
            ui.set_property_scroll_y(-session.inspector.property_scroll);
        }
    } else if !pdf {
        if session.inspector.restore {
            ui.invoke_reveal_dj_note();
        }
    } else {
        let state = &mut session.inspector;
        if state.dirty {
            ui.set_author_choices(ModelRc::new(VecModel::from(
                state
                    .review
                    .labels()
                    .into_iter()
                    .map(slint::SharedString::from)
                    .collect::<Vec<_>>(),
            )));
            ui.set_author_choice_index(state.review.choice_index() as i32);
        }
        let selected = state.visible_selection();
        ui.set_comment_count(state.review.visible.len() as i32);
        ui.set_comment_selected(selected.is_some());
        let height = ui.get_comment_view_height();
        if height <= 0.0 || !height.is_finite() {
            return;
        }
        let top = if state.restore {
            state.comment_scroll
        } else {
            (-ui.get_comment_scroll_y()).max(0.0)
        };
        let reveal = if std::mem::take(&mut state.reveal_selected) {
            selected.and_then(|id| {
                state
                    .review
                    .visible
                    .iter()
                    .position(|visible| *visible == id)
            })
        } else {
            None
        };
        let top = inspector::list_top(top, height, state.review.visible.len(), reveal);
        state.comment_scroll = top;
        ui.set_comment_scroll_y(-top);
        let range = state.range(top, height);
        if range != state.displayed || state.dirty {
            let rows = state.review.visible[range.clone()]
                .iter()
                .map(|&id| {
                    let record = &state.scan.records[id];
                    let replies = state.scan.replies.children(id).len();
                    CommentRow {
                        record_id: id as i32,
                        reply_count: replies as i32,
                        author: review_authors::display_name(&record.author).into(),
                        author_initials: review_authors::initials(&record.author).into(),
                        author_color: reviewer_color(&record.author),
                        author_ink: slint_color(review_authors::ink_for_color(reviewer_rgb(
                            &record.author,
                        ))),
                        subtitle: if let Some(parent) = state.reply_parent(id) {
                            let name = &state.scan.records[parent].author;
                            format!("Ответ → {}", review_authors::display_name(name)).into()
                        } else if record.modified.is_empty() && record.created.is_empty() {
                            record.kind.into()
                        } else {
                            format!(
                                "{} · {}",
                                record.kind,
                                inspector::pdf_date(if record.modified.is_empty() {
                                    &record.created
                                } else {
                                    &record.modified
                                })
                            )
                            .into()
                        },
                        preview: if record.contents.is_empty() {
                            "У пометки нет текстового сообщения".to_owned()
                        } else {
                            record.contents.chars().take(220).collect()
                        }
                        .into(),
                        page: (record.page + 1).to_string().into(),
                        selected: selected == Some(id),
                    }
                })
                .collect::<Vec<_>>();
            ui.set_comment_first(range.start as i32);
            ui.set_comment_rows(ModelRc::new(VecModel::from(rows)));
            state.displayed = range;
        }
        if state.dirty {
            let record = selected.and_then(|id| state.scan.records.get(id));
            let parent = selected.and_then(|id| state.reply_parent(id));
            let children = selected.map_or(&[][..], |id| state.scan.replies.children(id));
            let open = !children.is_empty() && state.reply_list == selected;
            ui.set_reply_count(children.len() as i32);
            ui.set_reply_list_open(open);
            let rows = if open {
                children
                    .iter()
                    .map(|&id| {
                        let child = &state.scan.records[id];
                        let text = child.contents.chars().take(180).collect::<String>();
                        let preview = text.split_whitespace().collect::<Vec<_>>().join(" ");
                        ReplyRow {
                            record_id: id as i32,
                            author: review_authors::display_name(&child.author).into(),
                            author_color: reviewer_color(&child.author),
                            filtered: !state.review.includes(&state.scan.records, id),
                            preview: if preview.is_empty() {
                                "Без текста".into()
                            } else {
                                preview.into()
                            },
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            ui.set_reply_rows(ModelRc::new(VecModel::from(rows)));
            ui.set_comment_parent_available(parent.is_some());
            ui.set_comment_parent_filtered(
                parent.is_some_and(|id| !state.review.includes(&state.scan.records, id)),
            );
            ui.set_comment_linked(
                record.is_some_and(|r| r.relation != paperflow_edit::replies::Relation::Plain),
            );
            ui.set_comment_has_text(record.is_some_and(|r| !r.contents.is_empty()));
            ui.set_comment_author_color(reviewer_color(record.map_or("", |r| r.author.as_str())));
            ui.set_comment_detail(
                record
                    .map(|r| {
                        let reply = parent
                            .map(|id| {
                                format!(
                                    "Ответ на сообщение · {}\n",
                                    review_authors::display_name(&state.scan.records[id].author)
                                )
                            })
                            .unwrap_or_default();
                        format!(
                            "{} · Страница {}\nАвтор: {}\n{reply}Создано: {}\nИзменено: {}\n\n{}",
                            r.kind,
                            r.page + 1,
                            review_authors::display_name(&r.author),
                            inspector::pdf_date(&r.created),
                            inspector::pdf_date(&r.modified),
                            if r.contents.is_empty() {
                                "У пометки нет текстового сообщения"
                            } else {
                                &r.contents
                            }
                        )
                    })
                    .unwrap_or_default()
                    .into(),
            );
        }
        if state.restore {
            ui.set_detail_scroll_y(-state.detail_scroll);
        }
    }
    let state = &mut session.inspector;
    let status = state.notice.clone().unwrap_or_else(|| {
        if state.comments {
            if pdf {
                state.comments_status(session.count)
            } else {
                ui.get_dj_status().to_string()
            }
        } else if state.properties.failed {
            "Не удалось прочитать свойства. Нажмите «Обновить».".into()
        } else if state.properties.value.as_ref().is_some_and(|m| m.limited) {
            "Часть длинных полей сокращена".into()
        } else if state.properties.value.is_none() {
            "Читаем свойства…".into()
        } else {
            "Данные документа · только чтение".into()
        }
    });
    ui.set_inspector_status(status.into());
    if state.restore {
        ui.set_inspector_scroll_y(-state.shell_scroll);
    } else {
        state.shell_scroll = (-ui.get_inspector_scroll_y()).max(0.0);
    }
    state.restore = false;
    state.dirty = false;
}

fn trim_cache(state: &mut DocumentSession) {
    while let Some(index) = state.cache.evict(&state.visible) {
        clear_raster(&state.pages, index);
    }
}

fn update_viewport(
    state: &mut DocumentSession,
    ui: &AppWindow,
    sender: &mpsc::Sender<WorkerRequest>,
    worker_visible: &RenderViewport,
) {
    update_pane(state, ui, sender, worker_visible, false);
}

fn update_pane(
    state: &mut DocumentSession,
    ui: &AppWindow,
    sender: &mpsc::Sender<WorkerRequest>,
    worker_visible: &RenderViewport,
    secondary: bool,
) {
    let Some(key) = state.key() else {
        return;
    };
    let (width, height, x, y, viewport) = if secondary {
        (
            ui.get_compare_width(),
            ui.get_compare_height(),
            ui.get_compare_x(),
            ui.get_compare_y(),
            &worker_visible.secondary,
        )
    } else {
        (
            ui.get_viewer_width(),
            ui.get_viewer_height(),
            ui.get_scroll_x(),
            ui.get_scroll_y(),
            &worker_visible.primary,
        )
    };
    if state.count == 0 || width <= 0.0 || height <= 0.0 {
        return;
    }
    let zoom = state.zoom_percent;
    let mode = state.zoom_mode;
    let layout_key = (
        width,
        (mode == ZoomMode::FitPage).then_some(height),
        mode,
        zoom,
        ui.window().scale_factor(),
    );
    let resized = state.layout_key != Some(layout_key);
    if resized
        && mode == ZoomMode::FitPage
        && state.reading_restore.is_none()
        && state.jump_to.is_none()
        && state.current_page > 0
    {
        // The final fitted sheet can start inside the previous page's gap
        // because of scroll clamping. Keep the current sheet when the search
        // panel changes the viewport height instead of anchoring that gap.
        state.jump_to = Some(state.current_page - 1);
    }
    let restoring = std::mem::take(&mut state.restore_scroll);
    let mut top = if restoring {
        state.scroll_top
    } else {
        (-y).max(0.0)
    };
    let mut scroll_x = if restoring { state.scroll_x } else { x };
    if resized {
        let layout = PageLayout::new(
            width,
            height,
            mode,
            zoom as f32 / 100.0,
            state.pages.iter().map(|row| (row.width_pt, row.height_pt)),
        )
        .snapped(ui.window().scale_factor());
        top = state.layout.remap_top(top, &layout);
        let old_overflow = state.layout_key.map_or(0.0, |(old_width, ..)| {
            (state.layout.width - old_width).max(0.0)
        });
        let horizontal_fraction = if old_overflow > 0.0 {
            (-scroll_x / old_overflow).clamp(0.0, 1.0)
        } else {
            0.5
        };
        scroll_x = -(layout.width - width).max(0.0) * horizontal_fraction;
        state.layout = layout;
        state.layout_key = Some(layout_key);
        if secondary {
            split_view::show_layout(ui, state);
        } else {
            ui.set_placements(ModelRc::new(VecModel::from(state.layout.pages.clone())));
            ui.set_document_width(state.layout.width);
            ui.set_document_height(state.layout.height);
        }
    }
    let reading_anchor = state
        .reading_restore
        .take()
        .and_then(|a| a.position(&state.layout, width));
    if let Some((_, y, x)) = reading_anchor {
        top = y;
        scroll_x = x;
    }
    let limit = state.layout.scroll_limit(height);
    let jump = state.jump_to.take();
    let region = state.jump_rect.take();
    let exact = state.nav.target.take();
    let mut top = jump.map_or(top, |index| state.layout.pages[index].y);
    if let (Some(index), Some(spot)) = (jump, exact.filter(|spot| Some(spot.page) == jump)) {
        let page = &state.layout.pages[index];
        top = page.y + spot.offset * page.height;
        if let Some(x) = spot.scroll_x {
            scroll_x = x.clamp(-(state.layout.width - width).max(0.0), 0.0);
        }
    }
    if let (Some(index), Some(rect)) = (jump, region) {
        let page = &state.layout.pages[index];
        let (image_width, image_height) = state
            .pages
            .row_data(index)
            .filter(|row| row.loaded)
            .map_or((page.width, page.height), |row| {
                page_layout::image_size(page, &row)
            });
        top = (page.y + (page.height - image_height) / 2.0 + rect.y * image_height
            - (height - rect.height * image_height).max(0.0) * 0.35)
            .max(page.y);
        let center_x =
            (state.layout.width - image_width) / 2.0 + (rect.x + rect.width / 2.0) * image_width;
        scroll_x = -(center_x - width / 2.0).clamp(0.0, (state.layout.width - width).max(0.0));
    }
    let scale = ui.window().scale_factor();
    // A fractional scroll offset would resample the page and soften the text.
    let top = (top.clamp(0.0, limit) * scale).round() / scale;
    if restoring || jump.is_some() || y != -top || resized || region.is_some() || x != scroll_x {
        if secondary {
            ui.set_compare_x(scroll_x);
            ui.set_compare_y(-top);
        } else {
            ui.set_scroll_x(scroll_x);
            ui.set_scroll_y(-top);
        }
    }
    let visible = state.layout.visible(top, height);
    if resized
        || reading_anchor.is_some()
        || jump.is_some()
        || state.scroll_top != top
        || state.current_page == 0
    {
        let current = reading_anchor
            .map(|a| a.0)
            .or(jump)
            .unwrap_or(visible.start.min(state.count - 1))
            + 1;
        if state.current_page != current || jump.is_some() || reading_anchor.is_some() {
            state.current_page = current;
            if !secondary {
                ui.set_current_page(current as i32);
                ui.set_page_input(current.to_string().into());
            }
        }
        state.scroll_top = top;
    }
    state.scroll_x = if secondary {
        ui.get_compare_x()
    } else {
        ui.get_scroll_x()
    };
    let targets = visible
        .clone()
        .filter_map(|index| {
            let page = &state.layout.pages[index];
            target_size(page.width, page.height, ui.window().scale_factor())
                .map(|size| (index, size))
        })
        .collect::<HashMap<_, _>>();
    if visible != state.visible || targets != state.raster_targets {
        state.quality_ready_at = Some(Instant::now() + Duration::from_millis(150));
        state.raster_targets = targets;
        state.pending.retain(|index, request| {
            visible.contains(index)
                && (request.preview || state.raster_targets.get(index) == Some(&request.size))
        });
        state.visible = visible;
        if secondary {
            ui.set_compare_first(state.visible.start as i32);
            ui.set_compare_count(state.visible.len() as i32);
        } else {
            ui.set_first_visible(state.visible.start as i32);
            ui.set_visible_count(state.visible.len() as i32);
        }
    }
    *viewport.lock().unwrap() = Some(RasterViewport {
        key,
        targets: state.raster_targets.clone(),
    });
    for index in state.visible.clone() {
        state.cache.touch(index);
        request_page(state, index, sender);
    }
    trim_cache(state);
    if secondary {
        return;
    }
    navigation::show(ui, state);
    let failed = state.visible.clone().find(|i| {
        state
            .failed_rasters
            .get(i)
            .is_some_and(|size| state.raster_targets.get(i) == Some(size))
    });
    let refining = state.visible.clone().any(|i| {
        state.pages.row_data(i).is_some_and(|row| {
            row.loaded
                && state.raster_targets.get(&i).is_some_and(|target| {
                    !matches(row.raster_width as u32, row.raster_height as u32, *target)
                })
        })
    });
    ui.set_render_notice(if let Some(index) = failed {
        format!("Не удалось повысить чёткость страницы {}", index + 1).into()
    } else if refining {
        "Повышаем чёткость…".into()
    } else {
        "".into()
    });
}

fn suspend_session(ui: &AppWindow, session: &mut DocumentSession) {
    if session.markdown.is_some() {
        return;
    }
    session.editor.suspend_image();
    session.margins.invalidate();
    session.suspend_timing();
    suspend_inspector(ui, session);
    suspend_outline(ui, session);
    if !session.outline.showing {
        suspend_thumbnails(ui, session);
    }
    ocr_ui::stop(session, ui);
    session.selection.suspend();
    paint_selection(ui, session);
    if !session.restore_scroll {
        let top = (-ui.get_scroll_y()).max(0.0);
        if session.scroll_top != top && session.count > 0 {
            session.current_page = (session.layout.visible(top, 1.0).start + 1).min(session.count);
        }
        session.scroll_top = top;
        session.scroll_x = ui.get_scroll_x();
        session.restore_scroll = true;
    }
    // Cancel work now, but keep the last viewport until the global LRU evicts it.
    session.parked_at = Some(Instant::now());
    session.pending.clear();
    session.raster_targets.clear();
    session.failed_rasters.clear();
    session.quality_ready_at = None;
}

fn show_selection(ui: &AppWindow, selection: &text_selection::SelectionState) {
    ui.set_has_selection(selection.selected.is_some());
    ui.set_selection_copying(selection.copying);
    ui.set_selection_notice(if !selection.message.is_empty() {
        selection.message.as_str().into()
    } else if selection.selected.is_some() {
        if selection.has_coarse_geometry() {
            "Выделено по OCR-зонам · Ctrl+C".into()
        } else {
            "Выделено · Ctrl+C".into()
        }
    } else if selection.has_coarse_geometry() {
        "OCR: выделение целых слов · Ctrl+C".into()
    } else {
        "".into()
    });
}

fn paint_selection(ui: &AppWindow, session: &mut DocumentSession) {
    let mut pages = std::mem::take(&mut session.selection.painted);
    pages.extend(session.visible.clone());
    for page in pages {
        let rects = if session.visible.contains(&page) {
            session.selection.rects(page)
        } else {
            Vec::new()
        };
        if !rects.is_empty() {
            session.selection.painted.insert(page);
        }
        if let Some(row) = session.pages.row_data(page) {
            session.pages.set_row_data(
                page,
                PdfPageRow {
                    selection: ModelRc::new(VecModel::from(
                        rects
                            .into_iter()
                            .map(|r| SelectionRect {
                                x: r.x,
                                y: r.y,
                                width: r.width,
                                height: r.height,
                            })
                            .collect::<Vec<_>>(),
                    )),
                    ..row
                },
            );
        }
    }
    show_selection(ui, &session.selection);
}

/// Same contain rectangle as the Slint Image and both overlay layers.
fn pointer_on_page(
    session: &DocumentSession,
    ui: &AppWindow,
    pointer: (f32, f32),
    snap: bool,
) -> Option<(usize, f32, f32, f32, f32)> {
    let x = pointer.0 - ui.get_scroll_x();
    let y = pointer.1 - ui.get_scroll_y();
    let pages = &session.layout.pages;
    let mut page = pages
        .partition_point(|p| p.y + p.height < y)
        .min(pages.len().checked_sub(1)?);
    if page > 0
        && y < pages[page].y
        && y - pages[page - 1].y - pages[page - 1].height < pages[page].y - y
    {
        page -= 1;
    }
    let placement = &pages[page];
    let row = session.pages.row_data(page).filter(|r| r.loaded)?;
    let (width, height) = page_layout::image_size(placement, &row);
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let left = (session.layout.width.max(ui.get_viewer_width()) - width) / 2.0;
    let top = placement.y + (placement.height - height) / 2.0;
    let (x, y) = ((x - left) / width, (y - top) / height);
    if !snap && (!(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y)) {
        return None;
    }
    Some((page, x, y, width, height))
}

fn selection_anchor(
    session: &DocumentSession,
    ui: &AppWindow,
    pointer: (f32, f32),
    snap: bool,
) -> Option<text_selection::Anchor> {
    let (page, x, y, width, height) = pointer_on_page(session, ui, pointer, snap)?;
    let layout = session
        .selection
        .layouts
        .get(&page)?
        .as_ref()
        .ok()?
        .as_ref()?;
    text_selection::hit_test(layout, x, y, width, height, snap)
        .map(|range| text_selection::Anchor { page, range })
}

/// Re-runs the pointer hover for the last known pointer position. Used when a
/// text layout or an OCR result arrives after the mouse has already stopped,
/// so the cursor switches to the text beam without any mouse movement.
pub(crate) fn refresh_hover(session: &DocumentSession, ui: &AppWindow) {
    let at = (ui.get_active_tool() == 0 && !session.editor.mode)
        .then(|| pointer_on_page(session, ui, (ui.get_hover_x(), ui.get_hover_y()), false))
        .flatten();
    navigation::hover(session, ui, at);
}

fn autoscroll_selection(session: &DocumentSession, ui: &AppWindow) {
    let Some(drag) = &session.selection.drag else {
        return;
    };
    if !drag.moved {
        return;
    }
    let speed = |p: f32, extent: f32| {
        if p < 32.0 {
            -((32.0 - p) * 0.6).min(24.0)
        } else if p > extent - 32.0 {
            ((p - extent + 32.0) * 0.6).min(24.0)
        } else {
            0.0
        }
    };
    ui.set_scroll_y(
        (ui.get_scroll_y() - speed(drag.pointer.1, ui.get_viewer_height()))
            .clamp(-session.layout.scroll_limit(ui.get_viewer_height()), 0.0),
    );
    ui.set_scroll_x(
        (ui.get_scroll_x() - speed(drag.pointer.0, ui.get_viewer_width())).clamp(
            -(session.layout.width - ui.get_viewer_width()).max(0.0),
            0.0,
        ),
    );
}

fn update_selection(
    session: &mut DocumentSession,
    ui: &AppWindow,
    tx: &mpsc::Sender<WorkerRequest>,
) {
    let Some(key) = session.key() else {
        return;
    };
    if session.format.is_none() {
        return;
    }
    let mut changed = session
        .selection
        .layouts
        .keys()
        .any(|p| !session.visible.contains(p));
    session.selection.retain(&session.visible);
    for index in session.visible.clone() {
        if !session.selection.layouts.contains_key(&index)
            && !session.selection.pending.contains_key(&index)
            && session.selection.pending.is_empty()
            && session.pages.row_data(index).is_some_and(|r| r.loaded)
        {
            let (ticket, cancelled) = session.selection.request(index);
            let _ = tx.send(WorkerRequest::SelectionLayout {
                key,
                index,
                ticket,
                cancelled,
            });
        }
    }
    if let Some(pointer) = session.selection.drag.as_ref().map(|d| d.pointer) {
        let focus = selection_anchor(session, ui, pointer, true);
        changed |= session.selection.move_to(pointer, focus);
    }
    if changed {
        paint_selection(ui, session);
    }
}

fn show_search(ui: &AppWindow, search: &search_state::SearchState) {
    ui.set_search_open(search.visible);
    ui.set_search_query(search.query.as_str().into());
    let note = !ui.get_md_token().is_empty() && !ui.get_split();
    let mut status =
        if note && !search.query.is_empty() && search.fatal.is_none() && !search.limited {
            if search.running {
                format!("Проверено строк · {} из {}", search.scanned, search.total)
            } else if search.hits.is_empty() {
                "Совпадений нет".to_owned()
            } else {
                format!("Проверено строк · {}", search.scanned)
            }
        } else {
            search.status()
        };
    if !note
        && search
            .selected
            .and_then(|i| search.hits.get(i))
            .is_some_and(|hit| hit.rects.is_empty())
    {
        status.push_str(" · Нет координат для подсветки");
    }
    if search
        .selected
        .and_then(|i| search.hits.get(i))
        .is_some_and(|hit| hit.rects.iter().any(|rect| rect.coarse))
    {
        status.push_str(" · Подсветка по OCR-зоне");
    }
    ui.set_search_status(status.into());
    ui.set_selected_search_hit(search.selected.map_or(-1, |index| index as i32));
    ui.set_search_has_results(!search.hits.is_empty());
    ui.set_search_counter(if search.query.is_empty() {
        "".into()
    } else {
        format!(
            "{} из {}{}",
            search.selected.map_or(0, |i| i + 1),
            search.hits.len(),
            if search.running || search.limited {
                "+"
            } else {
                ""
            }
        )
        .into()
    });
    ui.set_search_snippet(
        search
            .selected
            .and_then(|i| search.hits.get(i))
            .map_or_else(
                || "".into(),
                |hit| {
                    format!(
                        "{} {} · {}",
                        if note { "Строка" } else { "Стр." },
                        hit.page + 1,
                        hit.snippet
                    )
                    .into()
                },
            ),
    );
}

fn clear_search_highlights(session: &mut DocumentSession) {
    let mut previous = None;
    for hit in &session.search.hits {
        if previous == Some(hit.page) {
            continue;
        }
        previous = Some(hit.page);
        if let Some(row) = session.pages.row_data(hit.page) {
            session.pages.set_row_data(
                hit.page,
                PdfPageRow {
                    highlights: Default::default(),
                    ..row
                },
            );
        }
    }
    session.jump_rect = None;
    session.jump_to = None;
}

fn append_search_highlights(session: &DocumentSession, from: usize) {
    let mut next = from;
    while next < session.search.hits.len() {
        let page = session.search.hits[next].page;
        let mut marks = session
            .pages
            .row_data(page)
            .map(|row| row.highlights.iter().collect::<Vec<_>>())
            .unwrap_or_default();
        while let Some(hit) = session.search.hits.get(next).filter(|hit| hit.page == page) {
            for rect in &hit.rects {
                if let Some(existing) = marks.iter_mut().rev().take(256).find(|mark| {
                    mark.x == rect.x
                        && mark.y == rect.y
                        && mark.width == rect.width
                        && mark.height == rect.height
                        && mark.last_hit + 1 == next as i32
                }) {
                    // Several substring matches can share one DjVu word zone.
                    // Paint it once so alpha layers never obscure the text.
                    existing.last_hit = next as i32;
                } else {
                    marks.push(HighlightRect {
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                        hit: next as i32,
                        last_hit: next as i32,
                    });
                }
            }
            next += 1;
        }
        if let Some(row) = session.pages.row_data(page) {
            session.pages.set_row_data(
                page,
                PdfPageRow {
                    highlights: ModelRc::new(VecModel::from(marks)),
                    ..row
                },
            );
        }
    }
}

fn show_thumbnail_order(ui: &AppWindow, session: &DocumentSession) {
    let order: Vec<_> = session
        .thumbnails
        .order
        .iter()
        .map(|&id| id as i32)
        .collect();
    ui.set_thumbnail_order(ModelRc::from(order.as_slice()));
    ui.invoke_cancel_thumbnail_drag();
}
fn show_session(ui: &AppWindow, session: &DocumentSession) {
    show_thumbnail_order(ui, session);
    ui.set_context_has_ocr(!session.selection.ocr.is_empty());
    ui.set_ocr_busy(session.ocr_task.is_some());
    ui.set_djvu_saving(session.djvu_export.is_some());
    ui.set_ocr_notice(if session.djvu_export.is_some() {
        "Сохранение копии DjVu…".into()
    } else {
        session.ocr_restore_notice.take().into()
    });
    ui.set_active_tool(0);
    ui.set_drawing_now(false);
    ui.set_palette_open(false);
    ui.set_context_open(false);
    context_menu::show(ui, session);
    session.context.show_local(ui);
    ui.set_margins_open(session.margins.enabled);
    ui.set_margin_cards(ModelRc::default());
    ui.set_margin_focus_page(-1);
    edit_ui::show(ui, session);
    show_search(ui, &session.search);
    show_selection(ui, &session.selection);
    ui.set_pages(session.pages.clone());
    ui.set_thumbnails_open(session.thumbnails.open);
    ui.set_outline_mode(session.outline.showing);
    ui.set_inspector_open(session.inspector.open);
    ui.set_inspector_comments(session.inspector.comments);
    ui.set_outline_scroll_y(-session.outline.scroll_top);
    ui.set_thumbnail_scroll_y(-session.thumbnails.scroll_top);
    ui.set_has_document(session.count > 0);
    ui.set_smooth_scan(!session.original_scan && session.format == Some(DocumentFormat::Djvu));
    ui.set_is_djvu(session.format == Some(DocumentFormat::Djvu) && session.open_error.is_none());
    ui.set_busy(session.count == 0 && session.open_error.is_none());
    ui.set_page_count(session.count as i32);
    ui.set_zoom_mode(session.zoom_mode);
    ui.set_zoom_percent(session.zoom_percent);
    ui.set_current_page(session.current_page as i32);
    navigation::show(ui, session);
    if session.current_page > 0 {
        ui.set_page_input(session.current_page.to_string().into());
    }
    ui.set_placements(ModelRc::new(VecModel::from(session.layout.pages.clone())));
    ui.set_first_visible(session.visible.start as i32);
    ui.set_visible_count(session.visible.len() as i32);
    ui.set_document_width(session.layout.width);
    ui.set_document_height(session.layout.height);
    ui.set_scroll_y(-session.scroll_top);
    ui.set_scroll_x(session.scroll_x);
    // The pointer is not over any page of the freshly shown tab yet.
    ui.set_over_link(false);
    ui.set_hover_text(false);
    ui.set_open_timing(session.open_timing.clone());
    ui.set_open_error(session.open_error.as_deref().unwrap_or_default().into());
    let status = match &session.open_error {
        Some(message) => message.as_str().into(),
        None if session.count == 0 => "Читаем структуру документа…".into(),
        None => format!(
            "{} страниц · используйте колесо мыши для прокрутки",
            session.count
        )
        .into(),
    };
    ui.set_status_alert(false);
    ui.set_status_text(status);
}

fn show_active_tab(ui: &AppWindow, tabs: &TabManager, worker_visible: &RenderViewport) {
    *worker_visible.primary.lock().unwrap() = None;
    reset_document_view(ui);
    ui.set_status_alert(false);
    show_tab_strip(ui, tabs);
    if let Some(session) = tabs.active() {
        if let Some(note) = &session.markdown {
            note.activate(ui);
            ui.set_zoom_percent(session.zoom_percent);
            show_search(ui, &session.search);
            if session.search.visible {
                ui.invoke_focus_search_input();
            }
            return;
        }
        show_session(ui, session);
        if session.search.visible {
            ui.invoke_focus_search_input();
        } else {
            ui.invoke_focus_document();
        }
    } else {
        ui.set_status_text(
            "Откройте PDF или DjVu кнопкой или перетащите файл из Проводника.".into(),
        );
    }
}

fn show_tab_strip(ui: &AppWindow, tabs: &TabManager) {
    markdown::desk::sync_tools(ui, tabs);
    split_view::sync(ui, tabs);
    ui.set_tabs(ModelRc::new(VecModel::from(tabs.rows())));
    ui.set_active_tab(tabs.active_index().map_or(-1, |index| index as i32));
}

fn select_tab(
    ui: &AppWindow,
    tabs: &mut TabManager,
    worker_visible: &RenderViewport,
    index: usize,
) {
    let previous = tabs.active().map(|session| session.generation);
    if tabs.select(index) {
        if let Some(session) = previous.and_then(|id| tabs.session_mut(id)) {
            suspend_session(ui, session);
        }
        tabs.trim_parked();
        show_active_tab(ui, tabs, worker_visible);
    }
}

#[derive(Clone, Copy)]
enum CloseTarget {
    Tab(u64),
    Window,
}

fn close_tab_now(
    ui: &AppWindow,
    tabs: &mut TabManager,
    visible: &RenderViewport,
    tx: &mpsc::Sender<WorkerRequest>,
    index: usize,
) {
    let was_active = tabs.active_index() == Some(index);
    let close = tabs.close_target(index);
    if let Some(note) = tabs.session_at(index).and_then(|s| s.markdown.as_ref()) {
        note.detach(ui);
    }
    if tabs.close(index).is_some() {
        if was_active {
            show_active_tab(ui, tabs, visible);
        } else {
            show_tab_strip(ui, tabs);
        }
        if let Some(close) = close {
            let _ = tx.send(close);
        }
    }
}

fn confirm_closing(ui: &AppWindow, pending: &RefCell<Option<CloseTarget>>, target: CloseTarget) {
    *pending.borrow_mut() = Some(target);
    ui.set_close_note_count(0);
    let window = matches!(target, CloseTarget::Window);
    ui.set_confirm_close_title(
        if window {
            "Закрыть окно?"
        } else {
            "Закрыть вкладку?"
        }
        .into(),
    );
    ui.set_confirm_close_action(
        if window {
            "Закрыть окно"
        } else {
            "Закрыть и отбросить"
        }
        .into(),
    );
    ui.set_confirm_close_text(if window {
        format!("Подтверждённые PDF-правки можно восстановить после успешной записи снимка. {} Черновики и Undo/Redo не восстанавливаются. При ошибке резервной записи сохраните копию вручную перед выходом.",ui.get_recovery_checkpoint_notice())
    }else{"Есть несохранённые изменения, черновик. При закрытии вкладки её резервный снимок будет очищен. Вернитесь к документу и сохраните PDF в библиотеке или выберите «Сохранить копию…».".into()}.into());
    ui.set_confirm_close_open(true);
    ui.invoke_focus_close_cancel();
}

fn closing_notes(tabs: &TabManager, target: CloseTarget) -> Vec<(u64, String)> {
    (0..tabs.len())
        .filter_map(|i| tabs.session_at(i))
        .filter(|s| !matches!(target, CloseTarget::Tab(id) if id != s.generation))
        .filter(|s| s.markdown.as_ref().is_some_and(|n| n.dirty()))
        .map(|s| (s.generation, win_path::display_path(&s.path)))
        .collect()
}

fn ask_before_closing(
    ui: &AppWindow,
    pending: &RefCell<Option<CloseTarget>>,
    tabs: &TabManager,
    target: CloseTarget,
) {
    confirm_closing(ui, pending, target);
    let notes = closing_notes(tabs, target);
    if notes.is_empty() {
        return;
    }
    ui.set_close_note_count(notes.len() as i32);
    ui.set_confirm_close_title(if notes.len() == 1 {
        "Сохранить заметку?".into()
    } else {
        format!("Сохранить изменения в заметках ({})?", notes.len()).into()
    });
    ui.set_confirm_close_action("Не сохранять".into());
    let mut list = String::from(
        "При отказе от сохранения правки и резервные снимки этих заметок будут удалены после закрытия.\n",
    );
    for (_, name) in notes {
        list.push_str(&format!("\n• {name}"));
    }
    ui.set_confirm_close_text(list.into());
}

fn reset_document_view(ui: &AppWindow) {
    if ui.get_formula_mode() || ui.get_formula_open() {
        ui.invoke_formula_action("cancel".into());
    }
    ui.set_md_token("".into());
    ui.set_side_title("".into());
    ui.set_side_focused(false);
    ui.set_md_editing(false);
    ui.set_md_plan_mode(0);
    ui.set_md_plan_dialog(false);
    ui.set_edit_open(false);
    ui.set_edit_busy(false);
    ui.set_edit_dirty(false);
    ui.set_edit_can_save(false);
    ui.set_edit_can_copy(false);
    ui.set_edit_library_pdf(false);
    ui.set_edit_has_object(false);
    ui.set_edit_can_preview(false);
    ui.set_edit_can_apply(false);
    ui.set_edit_preview_visible(false);
    ui.set_edit_preview_bitmap(Image::default());
    ui.set_edit_replacement("".into());
    ui.set_edit_fonts(Default::default());
    ui.set_edit_font_index(0);
    ui.set_edit_font_size("".into());
    ui.set_edit_color_text("".into());
    ui.set_edit_color_index(0);
    ui.set_edit_color_sample(slint::Color::default());
    ui.set_edit_background_visible(false);
    ui.set_edit_changed(false);
    ui.set_block_screen(Default::default());
    ui.set_edit_status("".into());
    ui.set_context_open(false);
    ui.set_note_open(false);
    ui.set_delete_note_open(false);
    ui.set_author_filter_slot(!ui.get_author_filter_slot());
    show_selection(ui, &text_selection::SelectionState::default());
    show_search(ui, &search_state::SearchState::default());
    ui.set_has_document(false);
    ui.set_is_djvu(false);
    ui.set_busy(false);
    ui.set_open_timing("".into());
    ui.set_open_error("".into());
    ui.set_render_notice("".into());
    ui.set_page_count(0);
    ui.set_current_page(0);
    ui.set_page_input("".into());
    ui.set_visible_count(0);
    ui.set_first_visible(0);
    ui.set_thumbnail_visible_count(0);
    ui.set_thumbnail_first_visible(0);
    ui.set_thumbnails_open(false);
    ui.set_thumbnail_scroll_y(0.0);
    ui.set_outline_mode(false);
    ui.set_outline_rows(ModelRc::default());
    ui.set_outline_total_rows(0);
    ui.set_outline_first_visible(0);
    ui.set_outline_scroll_y(0.0);
    ui.set_outline_status("".into());
    ui.set_inspector_open(false);
    ui.set_margins_open(false);
    ui.set_margin_cards(ModelRc::default());
    ui.set_margin_focus_page(-1);
    ui.set_inspector_comments(false);
    ui.set_inspector_status("".into());
    ui.set_inspector_scroll_y(0.0);
    ui.set_property_rows(ModelRc::default());
    ui.set_property_content_height(0.0);
    ui.set_property_scroll_y(0.0);
    ui.set_comment_rows(ModelRc::default());
    ui.set_comment_count(0);
    ui.set_comment_first(0);
    ui.set_comment_scroll_y(0.0);
    ui.set_comment_selected(false);
    ui.set_reply_count(0);
    ui.set_reply_list_open(false);
    ui.set_reply_rows(ModelRc::default());
    ui.set_comment_has_text(false);
    ui.set_comment_detail("".into());
    ui.set_comment_author_color(reviewer_color(""));
    ui.set_author_choices(ModelRc::default());
    ui.set_author_choice_index(0);
    ui.set_author_filter_has_focus(false);
    ui.set_detail_scroll_y(0.0);
    ui.set_pages(ModelRc::default());
    ui.set_placements(ModelRc::default());
    ui.set_zoom_percent(100);
    ui.set_zoom_mode(ZoomMode::Manual);
    ui.set_document_width(0.0);
    ui.set_document_height(0.0);
    ui.set_scroll_x(0.0);
    ui.set_scroll_y(0.0);
}

fn open_path(
    ui: &AppWindow,
    state: &RefCell<TabManager>,
    worker_tx: &mpsc::Sender<WorkerRequest>,
    worker_visible: &RenderViewport,
    path: PathBuf,
) {
    ui.set_recent_open(false);
    if markdown::supported(&path) {
        if let Err(e) = markdown::open(ui, state, worker_visible, Some(path)) {
            markdown::error(e);
        }
        return;
    }
    if !is_document_path(&path) {
        ui.set_status_alert(true);
        ui.set_status_text("Поддерживаются PDF, DjVu и Markdown".into());
        return;
    }
    let mut tabs = state.borrow_mut();
    if let Some(index) = tabs.index_for_path(&path) {
        select_tab(ui, &mut tabs, worker_visible, index);
        if tabs
            .active()
            .is_some_and(|s| s.format.is_some() && s.open_error.is_none())
        {
            library::remember(&path);
        }
        if let Some(session) = tabs.active_mut()
            && session.open_error.is_some()
        {
            session.version.retry();
            session.open_error = worker_tx
                .send(WorkerRequest::Open {
                    path,
                    ticket: session.ticket(),
                })
                .err()
                .map(|_| "Поток чтения документов недоступен".into());
            session.restart_timing(Instant::now());
            show_active_tab(ui, &tabs, worker_visible);
        }
        return;
    }
    if let Some(session) = tabs.active_mut() {
        suspend_session(ui, session);
    }
    tabs.open(path.clone());
    let ticket = tabs.active().expect("new tab exists").ticket();
    if worker_tx
        .send(WorkerRequest::Open { path, ticket })
        .is_err()
        && let Some(session) = tabs.active_mut()
    {
        session.open_error = Some("Поток чтения документов недоступен".into());
    }
    show_active_tab(ui, &tabs, worker_visible);
}

fn toggle_navigation(ui: &AppWindow, session: &mut DocumentSession, outline: bool) {
    // When the library covered this exact view, reveal the existing scroll
    // position and cached thumbnails instead of toggling the panel closed.
    let covered = ui.get_project_open();
    ui.set_project_open(false);
    if covered && session.thumbnails.open && session.outline.showing == outline {
        return;
    }
    let open = !session.thumbnails.open || session.outline.showing != outline;
    set_navigation(ui, session, outline, open);
}

fn install_navigation(window: &AppWindow, state: Rc<RefCell<TabManager>>) {
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_toggle_thumbnails(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
                && session.count > 0
            {
                toggle_navigation(&ui, session, false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_move_thumbnail(move |from, gap| {
            if let Some(ui) = weak.upgrade()
                && let Some(s) = st.borrow_mut().active_mut()
                && s.format == Some(DocumentFormat::Pdf)
            {
                if from == -1 {
                    s.thumbnails.order.clear();
                } else if let (Ok(from), Ok(gap)) = (usize::try_from(from), usize::try_from(gap)) {
                    s.thumbnails.move_before(s.count, from, gap);
                }
                show_thumbnail_order(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_use_thumbnail(move |index| {
            if let Some(ui) = weak.upgrade()
                && let Ok(index) = usize::try_from(index)
                && let Some(session) = st.borrow_mut().active_mut()
                && ui.get_navigation_visible()
                && index < session.count
            {
                if index + 1 != session.current_page {
                    navigation::record(session, &ui);
                }
                session.go_to(index);
                if !ui.get_navigation_pinned() {
                    let outline = session.outline.showing;
                    set_navigation(&ui, session, outline, false);
                }
                ui.invoke_focus_document();
            }
        });
    }

    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_open_outline(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
                && session.count > 0
            {
                toggle_navigation(&ui, session, true);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_close_navigation(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
            {
                let outline = session.outline.showing;
                set_navigation(&ui, session, outline, false);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        window.on_toggle_outline(move |id| {
            if let Ok(id) = usize::try_from(id)
                && let Some(session) = st.borrow_mut().active_mut()
                && session.outline.showing
                && session.thumbnails.open
            {
                session.outline.toggle(id);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_use_outline(move |id| {
            if let Some(ui) = weak.upgrade()
                && let Ok(id) = usize::try_from(id)
                && let Some(session) = st.borrow_mut().active_mut()
                && session.outline.showing
                && session.thumbnails.open
                && let Some(page) = session
                    .outline
                    .activate(id)
                    .filter(|page| *page < session.count)
            {
                navigation::record(session, &ui);
                session.jump_to = Some(page);
                session.jump_rect = None;
                if !ui.get_navigation_pinned() {
                    let outline = session.outline.showing;
                    set_navigation(&ui, session, outline, false);
                }
                ui.invoke_focus_document();
            }
        });
    }
}

fn install_inspector(window: &AppWindow, state: Rc<RefCell<TabManager>>) {
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_toggle_inspector(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
                && session.count > 0
            {
                let (open, comments) = (!session.inspector.open, session.inspector.comments);
                set_inspector(&ui, session, open, comments);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_inspector_mode(move |comments| {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
                && session.count > 0
            {
                set_inspector(&ui, session, true, comments);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_close_inspector(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
            {
                let comments = session.inspector.comments;
                set_inspector(&ui, session, false, comments);
            }
        });
    }
    {
        let st = Rc::clone(&state);
        window.on_refresh_inspector(move || {
            if let Some(session) = st.borrow_mut().active_mut()
                && session.inspector.open
            {
                if session.format == Some(DocumentFormat::Djvu) && session.inspector.comments {
                    session.context.refresh_local();
                }
                session.inspector.refresh();
                session.margins.invalidate();
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_choose_author(move |index| {
            if let Some(ui) = weak.upgrade()
                && let Ok(index) = usize::try_from(index)
                && let Some(session) = st.borrow_mut().active_mut()
                && session.inspector.open
                && session.inspector.comments
                && session.format == Some(DocumentFormat::Pdf)
            {
                let state = &mut session.inspector;
                if !state.restore && state.visible_selection().is_some() {
                    state.detail_scroll = (-ui.get_detail_scroll_y()).max(0.0);
                }
                state.choose_author(index);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_show_replies(move |open| {
            if let Some(session) = st.borrow_mut().active_mut()
                && session.inspector.open
                && session.inspector.comments
                && session.inspector.visible_selection().is_some()
            {
                session.inspector.show_replies(open);
                if let Some(ui) = weak.upgrade() {
                    ui.invoke_focus_document();
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_use_comment(move |id, target| {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
                && session.inspector.open
                && session.inspector.comments
                && let Some(id) = (match target {
                    CommentTarget::Card | CommentTarget::Replies => usize::try_from(id).ok(),
                    CommentTarget::Parent => session.inspector.follow_reply(),
                    CommentTarget::Child => usize::try_from(id)
                        .ok()
                        .and_then(|i| session.inspector.follow_child(i)),
                })
                && session
                    .inspector
                    .review
                    .includes(&session.inspector.scan.records, id)
                && let Some(record) = session.inspector.scan.records.get(id)
                && record.page < session.count
            {
                let (page, rect) = (record.page, record.rect);
                if page + 1 != session.current_page {
                    navigation::record(session, &ui);
                }
                session.jump_to = Some(page);
                session.jump_rect = rect;
                session.inspector.select(id);
                if target == CommentTarget::Replies {
                    session.inspector.show_replies(true);
                }
                session.inspector.shell_scroll = ui.get_inspector_detail_reveal().max(0.0);
                ui.set_detail_scroll_y(0.0);
                ui.set_inspector_scroll_y(-session.inspector.shell_scroll);
                ui.invoke_focus_document();
            }
        });
    }
    {
        let st = Rc::clone(&state);
        window.on_copy_inspector(move || {
            if let Some(session) = st.borrow_mut().active_mut()
                && session.inspector.open
            {
                let text = if session.inspector.comments {
                    let Some(record) = session
                        .inspector
                        .visible_selection()
                        .and_then(|id| session.inspector.scan.records.get(id))
                    else {
                        return;
                    };
                    if record.contents.is_empty() {
                        return;
                    }
                    record.contents.clone()
                } else {
                    property_pairs(session)
                        .into_iter()
                        .map(|(label, value)| format!("{label}: {value}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let notice = match arboard::Clipboard::new()
                    .and_then(|mut clipboard| clipboard.set_text(text))
                {
                    Ok(()) => "Скопировано в буфер обмена",
                    Err(_) => "Буфер обмена недоступен. Повторите попытку.",
                };
                session.inspector.notice = Some(notice.into());
                session.inspector.dirty = true;
            }
        });
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    panic_log::install();
    let record_reading = true;
    let requested = std::env::args_os()
        .skip(1)
        .filter_map(|arg| std::path::absolute(arg).ok())
        .filter(|path| is_document_path(path))
        .collect::<Vec<_>>();
    // Keep ownership through the final profile writes, including library Drop.
    let owner = if record_reading {
        let started = settings::Store::system()
            .map_err(|_| std::io::Error::other("Профиль недоступен"))
            .and_then(|store| instance::Instance::enter(&store.directory, &requested));
        match started {
            Ok(Some(owner)) => Some(Rc::new(owner)),
            Ok(None) => return Ok(()),
            Err(error) => {
                rfd::MessageDialog::new()
                    .set_title("Digamma · Профиль")
                    .set_level(rfd::MessageLevel::Error)
                    .set_description(format!(
                        "Не удалось открыть профиль или передать документы в работающее окно. Проверьте доступ к папке профиля и повторите запуск.\n{error}"
                    ))
                    .show();
                return Ok(());
            }
        }
    } else {
        None
    };
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .select()?;
    let window = AppWindow::new()?;
    about::setup(&window);
    // Start the OS move on press, before the pointer can leave the narrow gap
    // next to the tabs. Windows takes capture, so the release may never reach Slint.
    let caption_window = window.as_weak();
    let mut previous_press: Option<(std::time::Instant, f64, f64)> = None;
    window.on_title_press(move |x, y| {
        let Some(ui) = caption_window.upgrade() else {
            return;
        };
        ui.window().with_winit_window(|native| {
            let Ok(origin) = native.outer_position() else {
                let _ = native.drag_window();
                return;
            };
            let scale = f64::from(ui.window().scale_factor());
            let pos = (
                f64::from(origin.x) + f64::from(x) * scale,
                f64::from(origin.y) + f64::from(y) * scale,
            );
            if previous_press.take().is_some_and(|(when, px, py)| {
                when.elapsed() < std::time::Duration::from_millis(500)
                    && (pos.0 - px).abs() <= 4.0 * scale
                    && (pos.1 - py).abs() <= 4.0 * scale
            }) {
                native.set_maximized(!native.is_maximized());
            } else {
                previous_press = Some((std::time::Instant::now(), pos.0, pos.1));
                if !native.is_maximized() {
                    let _ = native.drag_window();
                }
            }
        });
    });
    // A frameless maximized window may ignore HTCAPTION dragging. Restore only
    // after a real drag, keeping the same point of the title strip under the cursor.
    let drag_window = window.as_weak();
    window.on_restore_drag(move |fraction, press_y, x, y| {
        let Some(ui) = drag_window.upgrade() else {
            return;
        };
        ui.window().with_winit_window(|native| {
            if !native.is_maximized() {
                return;
            }
            let Ok(origin) = native.outer_position() else {
                return;
            };
            let scale = ui.window().scale_factor();
            native.set_maximized(false);
            let (left, top) = ui_layout::drag_origin(
                (origin.x, origin.y),
                (x, y),
                (fraction, press_y),
                native.outer_size().width,
                scale,
            );
            native.set_outer_position(slint::winit_030::winit::dpi::PhysicalPosition::new(
                left, top,
            ));
            let _ = native.drag_window();
        });
    });
    let (preferences_runtime, preferences) =
        settings_runtime::Runtime::start(settings::Store::system());
    settings_ui::apply_fonts(&window, &preferences);
    window.set_saved_dark(preferences.dark);
    window.set_saved_tab_size(i32::from(preferences.tab_size));
    window.set_saved_accent(i32::from(preferences.accent));
    let preferences_runtime = Rc::new(RefCell::new(preferences_runtime));
    let state = Rc::new(RefCell::new(TabManager::with_preferences(preferences)));
    let (reading_io, reading_boot) =
        reading_runtime::Runtime::start(reading_session::Store::system());
    let reading_io = Rc::new(RefCell::new(reading_io));
    let reading_enabled = Rc::new(std::cell::Cell::new(reading_boot.enabled));
    let exit_reading = Rc::new(RefCell::new(None::<reading_session::Session>));
    let library_writer = library::start(record_reading);
    window.global::<Desk>().on_retry_profile(library::retry);
    let recovery_directory = recovery::Runtime::directory();
    let mut recovery_io = if record_reading {
        recovery::Runtime::start(recovery_directory.clone())
    } else {
        recovery::Runtime::disabled()
    };
    let recovery_state = Rc::new(RefCell::new(recovery_ui::State::new(
        recovery_io.sink.clone(),
        recovery_directory.ok(),
    )));
    let frame_state = Rc::clone(&state);
    let weak = window.as_weak();
    let reports_frames = window
        .window()
        .set_rendering_notifier(move |phase, _api| {
            if !matches!(phase, slint::RenderingState::AfterRendering) {
                return;
            }
            if let Some(state) = frame_state.borrow_mut().active_mut()
                && state.first_raster_ready
                && let Some(started) = state.open_started.take()
            {
                let message = format!(
                    "{}: {:.0} мс",
                    state.first_frame_label(),
                    started.elapsed().as_secs_f64() * 1000.0
                );
                state.open_timing = message.as_str().into();
                let generation = state.generation;
                let frame_state = Rc::clone(&frame_state);
                let weak = weak.clone();
                Timer::single_shot(Duration::ZERO, move || {
                    if frame_state
                        .borrow()
                        .active()
                        .is_some_and(|session| session.generation == generation)
                        && let Some(ui) = weak.upgrade()
                    {
                        ui.set_open_timing(message.into());
                    }
                });
            }
        })
        .is_ok();
    // With our winit features only the GPU renderer accepts a frame notifier.
    window.set_surface_effects(reports_frames);
    let latest_visible = Arc::new(RenderViewport::new(None));
    let thumbnail_mailbox = Arc::new(thumbnails::Mailbox::default());
    window.set_thumbnail_row_height(thumbnails::ROW_HEIGHT);
    window.set_outline_row_height(outline_state::ROW_HEIGHT);
    window.set_comment_row_height(inspector::ROW_HEIGHT);
    let (worker_tx, worker_rx) = mpsc::channel::<WorkerRequest>();
    markdown::setup(&window, &state, &latest_visible, &worker_tx);
    split_view::install(&window, &state);
    let (result_tx, result_rx) = mpsc::sync_channel::<WorkerResponse>(32);
    let pending_close = Rc::new(RefCell::new(None::<CloseTarget>));
    recovery_ui::install(&window, &recovery_state, &worker_tx);
    edit_ui::install(&window, &state, &worker_tx);
    context_menu::install(&window, &state, &worker_tx);
    margins::install(&window, &state);
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_toggle_smoothing(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(s) = st.borrow_mut().active_mut()
                && s.format == Some(DocumentFormat::Djvu)
            {
                s.original_scan = !s.original_scan;
                ui.set_smooth_scan(!s.original_scan);
                s.pending.clear();
                s.failed_rasters.clear();
                s.cache = Default::default();
                for index in 0..s.count {
                    if s.pages
                        .row_data(index)
                        .is_some_and(|r| r.loaded || !r.error.is_empty())
                    {
                        clear_raster(&s.pages, index);
                    }
                }
            }
        });
    }
    page_output::install(&window, &state);
    let reset_preferences_window = Rc::new(std::cell::Cell::new(false));
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        let runtime = Rc::clone(&preferences_runtime);
        let reading_enabled = Rc::clone(&reading_enabled);
        let reading_io = Rc::clone(&reading_io);
        let reset = Rc::clone(&reset_preferences_window);
        window.on_open_settings(move || {
            if let Some(ui) = weak.upgrade() {
                let mut tabs = state.borrow_mut();
                tabs.capture_preferences();
                settings_ui::load_fonts(&ui);
                settings_ui::show(&ui, &tabs.preferences);
                ui.set_settings_restore_tabs(reading_enabled.get());
                ui.set_settings_notice(
                    format!("{} {}", runtime.borrow().notice, reading_io.borrow().notice).into(),
                );
                ui.set_settings_open(true);
                reset.set(false);
                ui.invoke_focus_settings_cancel();
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_settings_validate(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_settings_valid(
                    settings_ui::read(&ui, &state.borrow().preferences).is_some(),
                );
            }
        });
    }
    {
        let weak = window.as_weak();
        let reset = Rc::clone(&reset_preferences_window);
        window.on_settings_defaults(move || {
            if let Some(ui) = weak.upgrade() {
                settings_ui::show(&ui, &settings::Preferences::default());
                ui.set_settings_restore_tabs(true);
                reset.set(true);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        let runtime = Rc::clone(&preferences_runtime);
        let reset = Rc::clone(&reset_preferences_window);
        let reading_enabled = Rc::clone(&reading_enabled);
        let reading_io = Rc::clone(&reading_io);
        window.on_settings_finish(move |accepted| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if accepted {
                let mut tabs = state.borrow_mut();
                let base = if reset.get() {
                    settings::Preferences::default()
                } else {
                    tabs.preferences.clone()
                };
                let Some(prefs) = settings_ui::read(&ui, &base) else {
                    ui.set_settings_valid(false);
                    return;
                };
                if reset.get() {
                    settings_ui::restore_window(&ui, &prefs);
                }
                if let Some(s) = tabs.active_mut().filter(|s| s.markdown.is_none()) {
                    set_navigation(&ui, s, prefs.view.outline, prefs.view.navigation_open);
                    set_inspector(&ui, s, prefs.view.inspector_open, prefs.view.comments);
                    prefs.view.apply(s);
                    show_session(&ui, s);
                }
                settings_ui::apply_fonts(&ui, &prefs);
                ui.set_saved_dark(prefs.dark);
                ui.set_saved_tab_size(i32::from(prefs.tab_size));
                ui.set_saved_accent(i32::from(prefs.accent));
                if tabs.preferences.md_recover_drafts && !prefs.md_recover_drafts {
                    markdown::drafts::disable(&mut tabs);
                }
                tabs.preferences = prefs;
                runtime.borrow_mut().request_save();
                reading_enabled.set(ui.get_settings_restore_tabs());
                reading_io.borrow_mut().request_save();
            }
            reset.set(false);
            ui.set_settings_open(false);
            ui.invoke_focus_document();
        });
    }
    let (drop_tx, drop_rx) = mpsc::channel::<PathBuf>();
    let weak = window.as_weak();
    let zoom_state = Rc::clone(&state);
    window.on_change_zoom(move |steps| {
        if let Some(ui) = weak.upgrade()
            && (ui.get_has_document() || !ui.get_md_token().is_empty())
            && let Some(session) = zoom_state.borrow_mut().active_mut()
        {
            if session.markdown.is_some() && steps == 0 {
                session.zoom_percent = 100;
            }
            session.zoom_mode = ZoomMode::Manual;
            session.zoom_percent = (session.zoom_percent + 25 * steps).clamp(50, 200);
            ui.set_zoom_mode(session.zoom_mode);
            ui.set_zoom_percent(session.zoom_percent);
        }
    });
    let weak = window.as_weak();
    let zoom_state = Rc::clone(&state);
    window.on_fit_zoom(move |mode| {
        if let Some(ui) = weak.upgrade()
            && ui.get_has_document()
            && let Some(session) = zoom_state.borrow_mut().active_mut()
        {
            session.zoom_mode = mode;
            ui.set_zoom_mode(mode);
            if mode == ZoomMode::FitPage {
                // Reveal the whole current sheet immediately, even after scrolling into it.
                session.jump_to = session.current_page.checked_sub(1);
                session.jump_rect = None;
            }
        }
    });

    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let tx = worker_tx.clone();
        window.on_open_search(move || {
            if let Some(ui) = weak.upgrade()
                && (ui.get_has_document() || !ui.get_md_token().is_empty())
                && let Some(session) = st.borrow_mut().active_mut()
            {
                // A repeat press of the button or Ctrl+F closes the bar again
                // instead of silently re-opening it.
                if session.search.visible {
                    session.search.visible = false;
                    if let Some(note) = &mut session.markdown {
                        note.reveal_find(&ui, &session.search);
                    }
                    show_search(&ui, &session.search);
                    ui.invoke_leave_search_input();
                    return;
                }
                if let Some(note) = &mut session.markdown {
                    note.begin_find(&ui, &mut session.search);
                    show_search(&ui, &session.search);
                    ui.invoke_focus_search_input();
                    return;
                }
                if session.editor.mode {
                    session.editor.cancel(true, &mut session.version.guard, &tx);
                    edit_ui::show(&ui, session);
                }
                session.search.visible = true;
                session.reveal_search_hit();
                show_search(&ui, &session.search);
                ui.invoke_focus_search_input();
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_close_search(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
            {
                session.search.visible = false;
                if let Some(note) = &mut session.markdown {
                    note.reveal_find(&ui, &session.search);
                }
                show_search(&ui, &session.search);
                ui.invoke_leave_search_input();
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_change_search(move |query| {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
                && (session.count > 0 || session.markdown.is_some())
                && session.search.query != query.as_str()
            {
                if let Some(note) = &mut session.markdown {
                    note.edit_find(&mut session.search, query.to_string());
                    note.reveal_find(&ui, &session.search);
                } else {
                    clear_search_highlights(session);
                    session.search.edit(query.to_string(), session.count);
                }
                show_search(&ui, &session.search);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_navigate_search(move |backwards| {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
            {
                session.search.navigate(backwards);
                if let Some(note) = &mut session.markdown {
                    note.reveal_find(&ui, &session.search);
                } else {
                    let page = session
                        .search
                        .selected
                        .and_then(|i| session.search.hits.get(i))
                        .map(|hit| hit.page + 1);
                    if page.is_some_and(|page| page != session.current_page) {
                        navigation::record(session, &ui);
                    }
                    session.reveal_search_hit();
                }
                show_search(&ui, &session.search);
            }
        });
    }

    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_select_search_hit(move |index| {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
                && let Ok(index) = usize::try_from(index)
                && index < session.search.hits.len()
            {
                session.search.selected = Some(index);
                show_search(&ui, &session.search);
                ui.invoke_focus_search_input();
            }
        });
    }

    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_clear_selection(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(s) = st.borrow_mut().active_mut()
            {
                s.selection.clear();
                paint_selection(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let tx = worker_tx.clone();
        window.on_copy_selection(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(s) = st.borrow_mut().active_mut()
                && let Some(span) = s.selection.selected.clone()
            {
                s.selection.cancel_copy();
                s.selection.copying = true;
                s.selection.message = "Копируем текст…".into();
                let mut job = text_selection::CopyJob::new(
                    s.selection.revision,
                    span,
                    Arc::clone(&s.selection.copy_cancelled),
                );
                job.ocr = s.selection.ocr.clone();
                let _ = tx.send(WorkerRequest::CopySelection {
                    key: s.key().expect("opened document identity"),
                    job,
                });
                show_selection(&ui, &s.selection);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let tx = worker_tx.clone();
        window.on_selection_pointer(move |phase, x, y| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = st.borrow_mut();
            let Some(s) = tabs.active_mut() else {
                return;
            };
            if s.format.is_none() {
                return;
            }
            if context_menu::tools::pointer(s, &ui, phase, (x, y), &tx) {
                return;
            }
            if s.editor.mode {
                let mut start = (x, y);
                if s.editor.tool == 2 {
                    if phase == 0 {
                        s.editor.drag_start = Some(start);
                        return;
                    }
                    if phase == 3 {
                        s.editor.drag_start = None;
                        return;
                    }
                    if phase != 2 {
                        return;
                    }
                    let Some(origin) = s.editor.drag_start.take() else {
                        return;
                    };
                    start = origin;
                } else if phase != 0 {
                    return;
                }
                let hit = pointer_on_page(s, &ui, start, false);
                if hit.is_none()
                    && s.editor.tool != 0
                    && s.editor.selected.is_some()
                    && !s.editor.busy()
                    && let Some(key) = s.key()
                {
                    if s.editor.changed_draft() {
                        s.editor.finish_text(key, &tx);
                    } else {
                        s.editor.cancel(false, &mut s.version.guard, &tx);
                    }
                    edit_ui::show(&ui, s);
                    return;
                }
                if let Some((page, px, py, ..)) = hit
                    && let Some(row) = s.pages.row_data(page)
                    && let Some(key) = s.key()
                    && let Ok(page) = u32::try_from(page + 1)
                {
                    if s.editor.busy() {
                        return;
                    }
                    if s.editor.changed_draft() && s.editor.tool != 0 {
                        if s.editor.tool == 1 {
                            s.editor.finish_then(
                                key,
                                edit_state::AfterEdit::Select(
                                    page,
                                    PageSize {
                                        width: row.width_pt,
                                        height: row.height_pt,
                                    },
                                    (px, py),
                                ),
                                &tx,
                            );
                        } else {
                            s.editor.finish_text(key, &tx);
                        }
                        edit_ui::show(&ui, s);
                        return;
                    }
                    if s.editor.tool == 2 {
                        s.editor.manual = None;
                        s.editor.ocr = s.selection.ocr.get(&(page as usize - 1)).cloned();
                        if let Some((p, ex, ey, _, _)) = pointer_on_page(s, &ui, (x, y), true)
                            && p + 1 == page as usize
                            && (px - ex).abs() * row.width_pt > 5.
                            && (py - ey).abs() * row.height_pt > 3.
                        {
                            s.editor.manual = Some([
                                px.min(ex) * row.width_pt,
                                (1. - py.max(ey)) * row.height_pt,
                                px.max(ex) * row.width_pt,
                                (1. - py.min(ey)) * row.height_pt,
                            ]);
                        }
                    }
                    s.editor.choose(
                        key,
                        page,
                        PageSize {
                            width: row.width_pt,
                            height: row.height_pt,
                        },
                        (px, py),
                        &mut s.version.guard,
                        &tx,
                    );
                    edit_ui::show(&ui, s);
                    if s.editor.can_edit_text() {
                        ui.invoke_focus_edit_field();
                    }
                }
                return;
            }
            let pointer = (x, y);
            if ui.get_active_tool() == 0 {
                if phase == 0 {
                    s.nav.press = Some(pointer);
                } else if phase >= 2
                    && let Some(press) = s.nav.press.take()
                    && phase == 2
                    // A plain click selects text; only Ctrl + click follows a link.
                    && ui.get_md_control()
                    && (pointer.0 - press.0).hypot(pointer.1 - press.1) < 4.0
                    && let Some((page, px, py, ..)) = pointer_on_page(s, &ui, pointer, false)
                    && navigation::click(s, &ui, page, px, py)
                {
                    s.selection.drag = None;
                    return;
                }
            }
            match phase {
                0 => {
                    let anchor = selection_anchor(s, &ui, pointer, false);
                    s.selection.begin(pointer, anchor);
                    if s.selection.drag.is_none()
                        && let Some((page, ..)) = pointer_on_page(s, &ui, pointer, false)
                    {
                        s.selection.message = match s.selection.layouts.get(&page) {
                            None => "Подготавливаем текст страницы…".into(),
                            Some(Ok(None)) => "На этой странице нет доступного текста".into(),
                            Some(Err(error)) => error.clone(),
                            Some(Ok(Some(_))) => String::new(),
                        };
                    }
                    paint_selection(&ui, s);
                }
                1 | 2 => {
                    let focus = selection_anchor(s, &ui, pointer, true);
                    if s.selection.move_to(pointer, focus) {
                        paint_selection(&ui, s);
                    }
                    if phase == 2 {
                        let moved = s.selection.drag.take().is_some_and(|d| d.moved);
                        if moved {
                            context_menu::tools::selected(s, &ui, &tx);
                        }
                        if !moved
                            && s.search.visible
                            && let Some((page, x, y, ..)) = pointer_on_page(s, &ui, pointer, false)
                            && let Some(index) = s.search.hits.iter().position(|hit| {
                                hit.page == page
                                    && hit.rects.iter().any(|r| {
                                        x >= r.x
                                            && x <= r.x + r.width
                                            && y >= r.y
                                            && y <= r.y + r.height
                                    })
                            })
                        {
                            s.search.selected = Some(index);
                            show_search(&ui, &s.search);
                        }
                    }
                }
                _ => {
                    s.selection.drag = None;
                }
            }
        });
    }

    // Winit already registers the native OLE drop target on Windows.
    let weak = window.as_weak();
    let keyboard_tabs = Rc::clone(&state);
    let mut control = false;
    let mut shift = false;
    let mut alt_or_super = false;
    let mut pixel_scroll = 0.0_f64;
    window.window().on_winit_window_event(move |_, event| {
        if matches!(
            event,
            WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. }
        ) && weak.upgrade().is_some_and(|ui| {
            ui.get_formula_open()
                || ui.get_formula_mode()
                || ui.get_desk_open()
                || ui.get_md_diff_open()
                || ui.get_md_photo_open()
                || ui.get_md_switcher_open()
        }) {
            return EventResult::Propagate;
        }
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(ui) = weak.upgrade()
                    && (!ui.get_md_token().is_empty()
                        || ui.get_compare_index() >= 0
                        || ui.get_navigation_visible()
                        || ui.get_project_open())
                {
                    ui.set_md_pointer_x(position.x as f32 / ui.window().scale_factor());
                    ui.set_md_pointer(position.y as f32 / ui.window().scale_factor());
                }
                if let Some(ui) = weak.upgrade()
                    && ui.get_drag_index() >= 0
                {
                    let scale = ui.window().scale_factor();
                    ui.invoke_drag_motion(position.x as f32 / scale, position.y as f32 / scale);
                }
            }
            // Markdown draws its own right-click menu, so the text below never sees the click.
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } => {
                if let Some(ui) = weak.upgrade()
                    && !ui.get_md_token().is_empty()
                    && (ui.get_md_menu_hot() || ui.get_md_menu_open())
                {
                    ui.set_side_focused(ui.get_over_side());
                    ui.set_md_menu_request(ui.get_md_menu_request().wrapping_add(1));
                    return EventResult::PreventDefault;
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                // Clicks in the menu must not restart or clear the text selection.
                if let Some(ui) = weak.upgrade()
                    && !ui.get_md_token().is_empty()
                    && !ui.get_md_menu_open()
                    && !ui.get_over_app_menu()
                {
                    ui.set_side_focused(ui.get_over_side());
                    ui.set_md_pressed(true);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                if let Some(ui) = weak.upgrade()
                    && ui.get_drag_index() >= 0
                {
                    ui.invoke_finish_tab_drag();
                }
                if let Some(ui) = weak.upgrade() {
                    ui.set_md_pressed(false);
                }
            }
            WindowEvent::DroppedFile(path) => {
                let _ = drop_tx.send(path.clone());
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                let modifiers = modifiers.state();
                control = modifiers.control_key();
                if let Some(ui) = weak.upgrade() {
                    ui.set_md_control(control);
                }
                shift = modifiers.shift_key();
                if let Some(ui) = weak.upgrade() {
                    ui.set_md_shift(shift);
                }
                alt_or_super = modifiers.alt_key() || modifiers.super_key();
                pixel_scroll = 0.0;
            }
            WindowEvent::Focused(false) => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_quote_drag(0);
                    ui.set_quote_request(0);
                    ui.set_md_control(false);
                    ui.set_md_shift(false);
                    ui.set_md_pressed(false);
                    ui.set_md_menu_dismiss(ui.get_md_menu_dismiss().wrapping_add(1));
                    ui.set_drag_index(-1);
                    if ui.get_app_menu_open() || ui.get_tab_menu_open() {
                        ui.invoke_dismiss_shell();
                    }
                }
                control = false;
                shift = false;
                alt_or_super = false;
                pixel_scroll = 0.0;
                if let Some(s) = keyboard_tabs.borrow_mut().active_mut() {
                    s.selection.drag = None;
                }
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                if let Some(ui) = weak.upgrade() {
                    use slint::winit_030::winit::keyboard::{Key, NamedKey};
                    let key = &event.logical_key;
                    let pressed = event.state.is_pressed();
                    if pressed && ui.get_quote_drag() > 0 && *key == Key::Named(NamedKey::Escape) {
                        ui.set_quote_drag(0);
                        return EventResult::PreventDefault;
                    }
                    if (ui.get_formula_open() || ui.get_formula_mode())
                        && !ui.get_confirm_close_open()
                    {
                        if *key == Key::Named(NamedKey::Escape) {
                            if pressed && !event.repeat {
                                ui.invoke_formula_action("cancel".into());
                            }
                            return EventResult::PreventDefault;
                        }
                        if ui.get_formula_open() {
                            return EventResult::Propagate;
                        }
                    }
                    // The focused picker owns editing, navigation and dismissal.
                    // Do not let Ctrl+A, Enter or arrows reach the underlying tab.
                    if (ui.get_md_switcher_open() || ui.get_md_diff_open())
                        && !ui.get_confirm_close_open()
                    {
                        return EventResult::Propagate;
                    }
                    if ui.get_md_plan_dialog()
                        && !ui.get_confirm_close_open()
                        && !ui.get_app_menu_open()
                    {
                        if *key == Key::Named(NamedKey::Escape) {
                            if pressed && !event.repeat {
                                ui.invoke_md_plan(
                                    ui.get_md_token(),
                                    "cancel".into(),
                                    0,
                                    0,
                                    0,
                                    Default::default(),
                                );
                            }
                            return EventResult::PreventDefault;
                        }
                        return EventResult::Propagate;
                    }
                    if ui.get_md_photo_open() {
                        if *key == Key::Named(NamedKey::Escape) {
                            if pressed && !event.repeat {
                                ui.set_md_photo_open(false);
                            }
                            return EventResult::PreventDefault;
                        }
                        return EventResult::Propagate;
                    }
                    if ui.get_desk_open() {
                        if *key == Key::Named(NamedKey::Escape) {
                            if pressed && !event.repeat {
                                ui.global::<Desk>().invoke_action("close".into(), 0);
                            }
                            return EventResult::PreventDefault;
                        }
                        return EventResult::Propagate;
                    }
                    if ui.get_app_menu_open() || ui.get_tab_menu_open() || ui.get_about_open() {
                        if ui.get_about_open()
                            && control
                            && matches!(
                                event.logical_key.as_ref(),
                                Key::Character("c" | "C" | "с" | "С" | "a" | "A" | "ф" | "Ф")
                            )
                        {
                            return EventResult::Propagate;
                        }
                        if alt_or_super && *key == Key::Named(NamedKey::F4) {
                            return EventResult::Propagate;
                        }
                        if !pressed || control || alt_or_super {
                            return EventResult::PreventDefault;
                        }
                        match key {
                            Key::Named(NamedKey::Escape | NamedKey::F10) if !event.repeat => {
                                ui.invoke_dismiss_shell()
                            }
                            Key::Named(NamedKey::Enter | NamedKey::Space) if !event.repeat => {
                                if ui.get_about_open() {
                                    ui.invoke_dismiss_shell();
                                } else {
                                    return EventResult::Propagate;
                                }
                            }
                            _ if ui.get_about_open() => match key {
                                Key::Named(NamedKey::ArrowDown) => ui.invoke_scroll_about(1),
                                Key::Named(NamedKey::ArrowUp) => ui.invoke_scroll_about(-1),
                                Key::Named(NamedKey::PageDown) => ui.invoke_scroll_about(5),
                                Key::Named(NamedKey::PageUp) => ui.invoke_scroll_about(-5),
                                Key::Named(NamedKey::Home) => ui.invoke_scroll_about(-100),
                                Key::Named(NamedKey::End) => ui.invoke_scroll_about(100),
                                _ => {}
                            },
                            Key::Named(NamedKey::ArrowDown) => ui.invoke_step_app_menu(false),
                            Key::Named(NamedKey::ArrowUp) => ui.invoke_step_app_menu(true),
                            Key::Named(NamedKey::Tab) => ui.invoke_step_app_menu(shift),
                            _ => {}
                        }
                        return EventResult::PreventDefault;
                    }
                    if !alt_or_super
                        && !ui.get_recovery_open()
                        && !ui.get_settings_open()
                        && !ui.get_confirm_close_open()
                        && !ui.get_note_open()
                        && !ui.get_delete_note_open()
                    {
                        use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
                        let shortcut = |code| {
                            control && !shift && event.physical_key == PhysicalKey::Code(code)
                        };
                        if !ui.get_recent_open()
                            && !ui.get_md_token().is_empty()
                            && (!ui.get_split() || ui.get_side_focused())
                        {
                            if control && shift && !ui.get_split() {
                                let mode = match event.physical_key {
                                    PhysicalKey::Code(KeyCode::Digit1) => Some(0),
                                    PhysicalKey::Code(KeyCode::Digit2) => Some(1),
                                    PhysicalKey::Code(KeyCode::Digit3) => Some(2),
                                    _ => None,
                                };
                                if let Some(mode) = mode {
                                    if pressed && !event.repeat {
                                        ui.invoke_md_plan(
                                            ui.get_md_token(),
                                            "view".into(),
                                            mode,
                                            0,
                                            0,
                                            Default::default(),
                                        );
                                    }
                                    return EventResult::PreventDefault;
                                }
                            }
                            if ui.get_md_plan_mode() != 0 {
                                if *key == Key::Named(NamedKey::Escape)
                                    || (!control && *key == Key::Named(NamedKey::Enter))
                                {
                                    return EventResult::Propagate;
                                }
                                if shortcut(KeyCode::KeyY)
                                    || (control
                                        && event.physical_key == PhysicalKey::Code(KeyCode::KeyZ))
                                {
                                    if pressed && !event.repeat {
                                        let cmd = if shift || shortcut(KeyCode::KeyY) {
                                            "redo"
                                        } else {
                                            "undo"
                                        };
                                        ui.invoke_md_plan(
                                            ui.get_md_token(),
                                            cmd.into(),
                                            0,
                                            0,
                                            0,
                                            Default::default(),
                                        );
                                    }
                                    return EventResult::PreventDefault;
                                }
                            }
                            if shortcut(KeyCode::KeyG)
                                || (control
                                    && shift
                                    && event.physical_key == PhysicalKey::Code(KeyCode::KeyO))
                            {
                                if pressed && !event.repeat {
                                    ui.invoke_md_action(
                                        ui.get_md_token(),
                                        (if shift { "nav-outline" } else { "nav-line" }).into(),
                                        0,
                                        0,
                                        "".into(),
                                        0,
                                        0,
                                    );
                                }
                                return EventResult::PreventDefault;
                            }
                            if ui.get_md_nav_open() {
                                return EventResult::Propagate;
                            }
                            // Search the draft without leaving the editor. Reading retains
                            // the shared document search, which uses rendered text offsets.
                            let find_command = if shortcut(KeyCode::KeyH) {
                                Some("find-replace")
                            } else if shortcut(KeyCode::KeyF) && ui.get_md_editing() {
                                Some("find-open")
                            } else if ui.get_md_finder_open() && !control {
                                match key {
                                    Key::Named(NamedKey::Escape) => Some("find-close"),
                                    Key::Named(NamedKey::F3) if shift => Some("find-prev"),
                                    Key::Named(NamedKey::F3) => Some("find-next"),
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some(cmd) = find_command {
                                if pressed && !event.repeat {
                                    ui.invoke_md_action(
                                        ui.get_md_token(),
                                        cmd.into(),
                                        0,
                                        0,
                                        "".into(),
                                        0,
                                        0,
                                    );
                                }
                                return EventResult::PreventDefault;
                            }
                            if control
                                && shift
                                && event.physical_key == PhysicalKey::Code(KeyCode::KeyF)
                            {
                                if pressed && !event.repeat {
                                    ui.invoke_md_text_search();
                                }
                                return EventResult::PreventDefault;
                            }
                            if shortcut(KeyCode::KeyP) {
                                if pressed && !event.repeat {
                                    ui.invoke_md_quick_open();
                                }
                                return EventResult::PreventDefault;
                            }
                        }
                        if control
                            && shift
                            && !alt_or_super
                            && event.physical_key == PhysicalKey::Code(KeyCode::KeyL)
                        {
                            if pressed && !event.repeat {
                                ui.global::<Desk>().invoke_action("section".into(), 0);
                            }
                            return EventResult::PreventDefault;
                        }
                        if shortcut(KeyCode::KeyT) && !ui.get_reading_fullscreen() {
                            if pressed && !event.repeat && !ui.get_recent_open() {
                                ui.invoke_show_recent();
                            }
                            return EventResult::PreventDefault;
                        }
                        if ui.get_recent_open() {
                            let dismiss =
                                *key == Key::Named(NamedKey::Escape) || shortcut(KeyCode::KeyW);
                            if !ui.get_recent_error().is_empty() {
                                if pressed
                                    && !event.repeat
                                    && (dismiss
                                        || matches!(
                                            key,
                                            Key::Named(NamedKey::Enter | NamedKey::Space)
                                        ))
                                {
                                    ui.set_recent_error("".into());
                                    ui.invoke_focus_recent();
                                }
                                return EventResult::PreventDefault;
                            }
                            if pressed && !event.repeat {
                                if dismiss {
                                    ui.set_recent_open(false);
                                    ui.invoke_focus_document();
                                } else if shortcut(KeyCode::KeyO) {
                                    ui.invoke_choose_file();
                                } else if *key == Key::Named(NamedKey::F10) {
                                    ui.set_recent_open(false);
                                    ui.invoke_toggle_app_menu();
                                }
                            }
                            return if control
                                || matches!(
                                    key,
                                    Key::Named(NamedKey::Escape | NamedKey::F10 | NamedKey::F11)
                                ) {
                                EventResult::PreventDefault
                            } else {
                                EventResult::Propagate
                            };
                        }
                        if !ui.get_md_token().is_empty()
                            && (!ui.get_split()
                                || ui.get_side_focused()
                                || (shortcut(KeyCode::KeyS)
                                    && !ui.get_edit_open()
                                    && !ui.get_edit_library_pdf()))
                        {
                            if ui.get_split() && shortcut(KeyCode::KeyF) {
                                if pressed && !event.repeat {
                                    ui.invoke_side_action(true);
                                    ui.invoke_open_search();
                                }
                                return EventResult::PreventDefault;
                            }
                            if *key == Key::Named(NamedKey::ContextMenu) {
                                if pressed && !event.repeat {
                                    ui.set_md_menu_key(ui.get_md_menu_key().wrapping_add(1));
                                }
                                return EventResult::PreventDefault;
                            }
                            // Escape closes the menu; other keys close it and work as usual.
                            if pressed
                                && ui.get_md_menu_open()
                                && !matches!(
                                    key,
                                    Key::Named(NamedKey::Control | NamedKey::Shift | NamedKey::Alt)
                                )
                            {
                                ui.set_md_menu_dismiss(ui.get_md_menu_dismiss().wrapping_add(1));
                                ui.set_md_menu_open(false);
                                if *key == Key::Named(NamedKey::Escape) {
                                    return EventResult::PreventDefault;
                                }
                            }
                            if !ui.get_md_editing()
                                && !control
                                && !ui.get_search_input_focused()
                                && *key == Key::Named(NamedKey::Escape)
                                && keyboard_tabs
                                    .borrow()
                                    .shown_note()
                                    .and_then(|s| s.markdown.as_ref())
                                    .is_some_and(|n| n.has_selection())
                            {
                                if pressed && !event.repeat {
                                    ui.invoke_focus_document();
                                    ui.invoke_md_action(
                                        ui.get_md_token(),
                                        "read-clear".into(),
                                        0,
                                        0,
                                        "".into(),
                                        0,
                                        0,
                                    );
                                }
                                return EventResult::PreventDefault;
                            }
                            if !ui.get_md_editing()
                                && !ui.get_search_input_focused()
                                && (shortcut(KeyCode::KeyA) || shortcut(KeyCode::KeyC))
                            {
                                if pressed && !event.repeat {
                                    let cmd = if shortcut(KeyCode::KeyA) {
                                        "read-all"
                                    } else {
                                        "read-copy"
                                    };
                                    ui.invoke_md_action(
                                        ui.get_md_token(),
                                        cmd.into(),
                                        0,
                                        0,
                                        "".into(),
                                        0,
                                        0,
                                    );
                                }
                                return EventResult::PreventDefault;
                            }
                            if !ui.get_md_editing()
                                && !ui.get_search_input_focused()
                                && (shortcut(KeyCode::KeyY)
                                    || (control
                                        && event.physical_key == PhysicalKey::Code(KeyCode::KeyZ)))
                            {
                                if pressed && !event.repeat {
                                    let redo = shift || shortcut(KeyCode::KeyY);
                                    ui.invoke_md_action(
                                        ui.get_md_token(),
                                        (if redo { "task-redo" } else { "task-undo" }).into(),
                                        0,
                                        0,
                                        "".into(),
                                        0,
                                        0,
                                    );
                                }
                                return EventResult::PreventDefault;
                            }
                            let save =
                                control && event.physical_key == PhysicalKey::Code(KeyCode::KeyS);
                            let toggle = shortcut(KeyCode::KeyE)
                                || (!control
                                    && *key == Key::Named(NamedKey::Escape)
                                    && ui.get_md_editing());
                            if save || toggle {
                                if pressed && !event.repeat {
                                    if save {
                                        let weak = ui.as_weak();
                                        let token = ui.get_md_token();
                                        Timer::single_shot(Duration::ZERO, move || {
                                            if let Some(ui) = weak.upgrade()
                                                && ui.get_md_token() == token
                                            {
                                                ui.invoke_md_save(shift);
                                            }
                                        });
                                    } else if *key == Key::Named(NamedKey::Escape) {
                                        if !markdown::close_popup(&ui) {
                                            if ui.get_reading_fullscreen() {
                                                ui.invoke_toggle_reading();
                                            } else {
                                                ui.invoke_md_toggle();
                                            }
                                        }
                                    } else {
                                        ui.invoke_md_toggle();
                                    }
                                }
                                return EventResult::PreventDefault;
                            }
                            if control {
                                let steps =
                                    match event.physical_key {
                                        PhysicalKey::Code(KeyCode::Equal | KeyCode::NumpadAdd) => {
                                            Some(1)
                                        }
                                        PhysicalKey::Code(
                                            KeyCode::Minus | KeyCode::NumpadSubtract,
                                        ) if !shift => Some(-1),
                                        PhysicalKey::Code(KeyCode::Digit0 | KeyCode::Numpad0)
                                            if !shift =>
                                        {
                                            Some(0)
                                        }
                                        _ => None,
                                    };
                                if let Some(steps) = steps {
                                    if pressed {
                                        if ui.get_split() {
                                            ui.invoke_zoom_note(steps);
                                        } else {
                                            ui.invoke_change_zoom(steps);
                                        }
                                    }
                                    return EventResult::PreventDefault;
                                }
                            }
                        }
                        let move_key = control
                            && shift
                            && matches!(key, Key::Named(NamedKey::PageUp | NamedKey::PageDown));
                        if move_key && !ui.get_text_input_focused() && !ui.get_reading_fullscreen()
                        {
                            if pressed && !event.repeat {
                                let i = ui.get_active_tab();
                                ui.invoke_move_tab(
                                    i,
                                    if *key == Key::Named(NamedKey::PageUp) {
                                        i - 1
                                    } else {
                                        i + 1
                                    },
                                );
                            }
                            return EventResult::PreventDefault;
                        }
                        if !control && *key == Key::Named(NamedKey::F10) {
                            if pressed && !event.repeat {
                                if shift {
                                    ui.invoke_show_tab_menu(ui.get_active_tab());
                                } else {
                                    ui.invoke_toggle_app_menu();
                                }
                            }
                            return EventResult::PreventDefault;
                        }
                        let exit = *key == Key::Named(NamedKey::Escape)
                            && ui.get_reading_fullscreen()
                            && !ui.get_search_open()
                            && !ui.get_context_open()
                            && !ui.get_has_selection();
                        if !shift && !control && (exit || *key == Key::Named(NamedKey::F11)) {
                            if pressed && !event.repeat {
                                ui.invoke_toggle_reading();
                            }
                            return EventResult::PreventDefault;
                        }
                    }
                }
                if let Some(ui) = weak.upgrade()
                    && ui.get_recovery_open()
                {
                    use slint::winit_030::winit::keyboard::{Key, NamedKey};
                    if event.state.is_pressed() && !event.repeat {
                        if event.logical_key == Key::Named(NamedKey::Escape) {
                            ui.invoke_recovery_close();
                            return EventResult::PreventDefault;
                        }
                        if !control
                            && !alt_or_super
                            && event.logical_key == Key::Named(NamedKey::Tab)
                        {
                            ui.invoke_step_recovery_focus(shift);
                            return EventResult::PreventDefault;
                        }
                    }
                    if control {
                        return EventResult::PreventDefault;
                    }
                    return EventResult::Propagate;
                }
                if let Some(ui) = weak.upgrade()
                    && ui.get_settings_open()
                {
                    use slint::winit_030::winit::keyboard::{Key, NamedKey};
                    if event.state.is_pressed() && !event.repeat {
                        if event.logical_key == Key::Named(NamedKey::Escape) {
                            ui.invoke_settings_finish(false);
                            return EventResult::PreventDefault;
                        }
                        if !control
                            && !alt_or_super
                            && event.logical_key == Key::Named(NamedKey::Tab)
                        {
                            ui.invoke_step_settings_focus(shift);
                            return EventResult::PreventDefault;
                        }
                    }
                    if control || event.logical_key == Key::Named(NamedKey::Tab) {
                        use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
                        if event.logical_key == Key::Named(NamedKey::Tab)
                            || matches!(
                                event.physical_key,
                                PhysicalKey::Code(
                                    KeyCode::KeyO | KeyCode::KeyW | KeyCode::KeyF | KeyCode::KeyS
                                )
                            )
                        {
                            return EventResult::PreventDefault;
                        }
                    }
                    return EventResult::Propagate;
                }
                if let Some(ui) = weak.upgrade()
                    && ui.get_confirm_close_open()
                {
                    if event.state.is_pressed() && !event.repeat {
                        use shortcuts::DialogAction;
                        match shortcuts::dialog_action(
                            &event.logical_key,
                            shortcuts::Modifiers {
                                control,
                                shift,
                                alt_or_super,
                            },
                        ) {
                            Some(DialogAction::Cancel) => ui.invoke_confirm_close(false),
                            Some(DialogAction::Toggle) => {
                                ui.invoke_step_close_focus();
                                if shift && ui.get_close_note_count() > 0 {
                                    ui.invoke_step_close_focus();
                                }
                            }
                            Some(DialogAction::FocusContinue) => ui.invoke_focus_close_cancel(),
                            Some(DialogAction::FocusDiscard) => ui.invoke_focus_close_discard(),
                            Some(DialogAction::Accept) if ui.get_close_save_focused() => {
                                ui.invoke_save_before_close()
                            }
                            Some(DialogAction::Accept) => {
                                ui.invoke_confirm_close(ui.get_close_discard_focused())
                            }
                            None => {}
                        }
                    }
                    return EventResult::PreventDefault;
                }
                if let Some(ui) = weak.upgrade()
                    && ui.get_delete_note_open()
                {
                    if event.state.is_pressed() && !event.repeat {
                        use shortcuts::DialogAction;
                        match shortcuts::dialog_action(
                            &event.logical_key,
                            shortcuts::Modifiers {
                                control,
                                shift,
                                alt_or_super,
                            },
                        ) {
                            Some(DialogAction::Cancel) => ui.invoke_delete_note_finish(false),
                            Some(DialogAction::Toggle) => ui.invoke_step_delete_focus(),
                            Some(DialogAction::FocusContinue) => ui.invoke_focus_delete_cancel(),
                            Some(DialogAction::FocusDiscard) => ui.invoke_focus_delete_preview(),
                            Some(DialogAction::Accept) => {
                                ui.invoke_delete_note_finish(ui.get_delete_preview_focused())
                            }
                            None => {}
                        }
                    }
                    return EventResult::PreventDefault;
                }
                if let Some(ui) = weak.upgrade()
                    && ui.get_note_open()
                {
                    use slint::winit_030::winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};
                    if event.logical_key == Key::Named(NamedKey::Escape) {
                        if event.state.is_pressed() && !event.repeat {
                            ui.invoke_note_finish(false);
                        }
                        return EventResult::PreventDefault;
                    }
                    if control
                        && matches!(
                            event.physical_key,
                            PhysicalKey::Code(
                                KeyCode::KeyO
                                    | KeyCode::KeyW
                                    | KeyCode::Tab
                                    | KeyCode::KeyF
                                    | KeyCode::KeyS
                            )
                        )
                    {
                        return EventResult::PreventDefault;
                    }
                    return EventResult::Propagate;
                }
                if let Some(ui) = weak.upgrade()
                    && ui.get_context_open()
                {
                    use slint::winit_030::winit::keyboard::{Key, NamedKey};
                    if event.logical_key == Key::Named(NamedKey::Escape) {
                        if event.state.is_pressed() {
                            ui.set_context_open(false);
                            ui.invoke_focus_document();
                        }
                        return EventResult::PreventDefault;
                    }
                }
                if let Some(ui) = weak.upgrade()
                    && (ui.get_thumbnail_dragging()
                        || ui.get_palette_open()
                        || ui.get_active_tool() != 0)
                    && event.logical_key
                        == slint::winit_030::winit::keyboard::Key::Named(
                            slint::winit_030::winit::keyboard::NamedKey::Escape,
                        )
                {
                    if event.state.is_pressed() && !event.repeat {
                        if ui.get_thumbnail_dragging() {
                            ui.invoke_cancel_thumbnail_drag();
                        } else if ui.get_palette_open() {
                            ui.invoke_dismiss_palette();
                        } else {
                            ui.invoke_tool_select(0);
                        }
                    }
                    return EventResult::PreventDefault;
                }
                if control
                    && !shift
                    && !alt_or_super
                    && let Some(ui) = weak.upgrade()
                    && ui.get_has_document()
                    && matches!(
                        event.physical_key,
                        slint::winit_030::winit::keyboard::PhysicalKey::Code(
                            slint::winit_030::winit::keyboard::KeyCode::KeyP
                                | slint::winit_030::winit::keyboard::KeyCode::KeyD
                        )
                    )
                {
                    if event.state.is_pressed() && !event.repeat {
                        let print = event.physical_key
                            == slint::winit_030::winit::keyboard::PhysicalKey::Code(
                                slint::winit_030::winit::keyboard::KeyCode::KeyP,
                            );
                        let weak = ui.as_weak();
                        Timer::single_shot(Duration::ZERO, move || {
                            if let Some(ui) = weak.upgrade() {
                                if print {
                                    ui.invoke_output_page(2);
                                } else {
                                    ui.invoke_inspector_mode(false);
                                }
                            }
                        });
                    }
                    return EventResult::PreventDefault;
                }
                if let Some(ui) = weak.upgrade()
                    && let Some(action) = shortcuts::resolve(
                        &event.physical_key,
                        &event.logical_key,
                        shortcuts::Modifiers {
                            control,
                            shift,
                            alt_or_super,
                        },
                        shortcuts::Context {
                            has_document: (ui.get_has_document() && !ui.get_side_focused())
                                || (!ui.get_md_token().is_empty() && !ui.get_md_editing()),
                            text_input: ui.get_text_input_focused(),
                            search_input: ui.get_search_input_focused(),
                            viewer: ui.get_viewer_focused() && !ui.get_side_focused(),
                            author_picker: ui.get_author_filter_focused(),
                            format_picker: ui.get_edit_font_focused(),
                            search_open: ui.get_search_open(),
                            has_selection: ui.get_has_selection(),
                            edit_mode: ui.get_edit_open() && !ui.get_side_focused(),
                            library_pdf: ui.get_edit_library_pdf() && !ui.get_side_focused(),
                            pdf_history: ui.get_has_document()
                                && !ui.get_side_focused()
                                && (ui.get_edit_can_undo() || ui.get_edit_can_redo()),
                        },
                    )
                {
                    if event.state.is_pressed() && (!event.repeat || action.repeats()) {
                        use shortcuts::Action;
                        match action {
                            Action::SaveLibrary => ui.invoke_edit_save_library(),
                            Action::Open | Action::SaveCopy => {
                                // The native dialog pumps Windows messages. Open
                                // it after this Winit event hook has returned.
                                let weak = ui.as_weak();
                                let save = action == Action::SaveCopy;
                                Timer::single_shot(Duration::ZERO, move || {
                                    if let Some(ui) = weak.upgrade() {
                                        if save {
                                            ui.invoke_edit_save();
                                        } else {
                                            ui.invoke_choose_file();
                                        }
                                    }
                                });
                            }
                            Action::Close => ui.invoke_close_file(),
                            Action::SwitchTab(backwards) => {
                                let next = keyboard_tabs.borrow().adjacent_index(backwards);
                                if let Some(index) = next {
                                    ui.invoke_select_tab(index as i32);
                                }
                            }
                            Action::Search => ui.invoke_open_search(),
                            Action::CloseSearch => ui.invoke_close_search(),
                            Action::SearchHit(backwards) => ui.invoke_navigate_search(backwards),
                            Action::EditField(action) => ui.invoke_edit_shortcut(action),
                            Action::CopySelection => ui.invoke_copy_selection(),
                            Action::ClearSelection => ui.invoke_clear_selection(),
                            Action::CancelEdit => ui.invoke_edit_escape(),
                            Action::History(redo) => ui.invoke_edit_history(redo),
                            Action::Zoom(steps) => ui.invoke_change_zoom(steps),
                            Action::FitWidth => ui.invoke_fit_zoom(ZoomMode::FitWidth),
                            Action::Scroll(command) => {
                                if !ui.get_md_token().is_empty()
                                    && (!ui.get_split() || ui.get_side_focused())
                                {
                                    use shortcuts::Scroll;
                                    let step = match command {
                                        Scroll::ScreenUp => -1,
                                        Scroll::ScreenDown => 1,
                                        Scroll::Start => -2,
                                        Scroll::End => 2,
                                    };
                                    ui.invoke_md_action(
                                        ui.get_md_token(),
                                        "read-scroll".into(),
                                        step,
                                        0,
                                        "".into(),
                                        0,
                                        0,
                                    );
                                } else if let Some(session) =
                                    keyboard_tabs.borrow_mut().active_mut()
                                    && let Some(top) = shortcuts::scroll_target(
                                        -ui.get_scroll_y(),
                                        ui.get_viewer_height(),
                                        session.layout.scroll_limit(ui.get_viewer_height()),
                                        command,
                                    )
                                {
                                    session.jump_to = None;
                                    session.jump_rect = None;
                                    session.restore_scroll = false;
                                    session.selection.drag = None;
                                    ui.set_scroll_y(-top);
                                    if command == shortcuts::Scroll::Start {
                                        ui.set_scroll_x(0.0);
                                    }
                                }
                            }
                        }
                    }
                    return EventResult::PreventDefault;
                }
            }
            WindowEvent::MouseWheel { delta, .. }
                if control
                    && let Some(ui) = weak.upgrade()
                    && !ui.get_app_menu_open()
                    && !ui.get_tab_menu_open()
                    && !ui.get_about_open()
                    && !ui.get_confirm_close_open()
                    && !ui.get_settings_open()
                    && !ui.get_recent_open()
                    && !ui.get_recovery_open()
                    && !ui.get_over_sidebar()
                    && (ui.get_has_document() || !ui.get_md_token().is_empty()) =>
            {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => i32::from(*y > 0.0) - i32::from(*y < 0.0),
                    MouseScrollDelta::PixelDelta(position) => {
                        pixel_scroll += position.y;
                        let steps = (pixel_scroll / 40.0).trunc();
                        pixel_scroll -= steps * 40.0;
                        steps as i32
                    }
                };
                if steps != 0 {
                    if ui.get_over_comparison() {
                        ui.invoke_compare_zoom(steps.clamp(-6, 6));
                    } else if ui.get_over_side() {
                        ui.invoke_zoom_note(steps.clamp(-6, 6));
                    } else {
                        ui.invoke_change_zoom(steps.clamp(-6, 6));
                    }
                }
                return EventResult::PreventDefault;
            }
            _ => {}
        }
        EventResult::Propagate
    });

    let document_thread = if record_reading {
        document_worker::spawn_with_recovery(
            worker_rx,
            result_tx,
            Arc::clone(&latest_visible),
            Arc::clone(&thumbnail_mailbox),
            Some(recovery_io.sink.clone()),
        )
    } else {
        document_worker::spawn(
            worker_rx,
            result_tx,
            Arc::clone(&latest_visible),
            Arc::clone(&thumbnail_mailbox),
        )
    };

    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_close_file(move || {
            let active = st.borrow().active_index();
            if let Some(index) = active
                && let Some(ui) = weak.upgrade()
            {
                ui.invoke_close_tab(index as i32);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let tx = worker_tx.clone();
        let visible = Arc::clone(&latest_visible);
        let pending = Rc::clone(&pending_close);
        window.on_close_tab(move |index| {
            let mut tabs = st.borrow_mut();
            if let Some(ui) = weak.upgrade()
                && let Ok(index) = usize::try_from(index)
            {
                if let Some(s) = tabs.session_at(index)
                    && (s.editor.at_risk()
                        || s.context.at_risk()
                        || s.markdown.as_ref().is_some_and(|n| n.dirty()))
                {
                    ask_before_closing(&ui, &pending, &tabs, CloseTarget::Tab(s.generation));
                    return;
                }
                close_tab_now(&ui, &mut tabs, &visible, &tx, index);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let pending = Rc::clone(&pending_close);
        let exit_reading = Rc::clone(&exit_reading);
        let reading_enabled = Rc::clone(&reading_enabled);
        window.window().on_close_requested(move || {
            if let Some(ui) = weak.upgrade()
                && (ui.get_recovery_busy() || ui.get_confirm_close_open())
            {
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_app_menu_open(false);
                ui.set_tab_menu_open(false);
                ui.set_about_open(false);
                ui.set_settings_open(false);
                ui.set_md_switcher_open(false);
                if ui.get_md_diff_open() {
                    ui.invoke_md_diff_action("close".into());
                }
                let mut tabs = st.borrow_mut();
                tabs.capture_preferences();
                settings_ui::capture_window(&ui, &mut tabs.preferences);
            }
            if st.borrow().has_unsaved_edits()
                && let Some(ui) = weak.upgrade()
            {
                ask_before_closing(&ui, &pending, &st.borrow(), CloseTarget::Window);
                slint::CloseRequestResponse::KeepWindowShown
            } else if !library::confirm_exit() {
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                *exit_reading.borrow_mut() =
                    Some(reading_session::Session::capture(&st.borrow(), reading_enabled.get()).0);
                slint::CloseRequestResponse::HideWindow
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let pending = Rc::clone(&pending_close);
        let tx = worker_tx.clone();
        let visible = Arc::clone(&latest_visible);
        let exit_reading = Rc::clone(&exit_reading);
        let reading_enabled = Rc::clone(&reading_enabled);
        let save_state = st.clone();
        let save_ui = weak.clone();
        let save_pending = pending.clone();
        window.on_save_before_close(move || {
            let Some(ui) = save_ui.upgrade() else { return };
            let Some(target) = *save_pending.borrow() else {
                return;
            };
            if !ui.get_confirm_close_open()
                || ui.get_close_note_count() == 0
                || ui.get_close_saving()
            {
                return;
            }
            ui.set_close_saving(true);
            let notes = closing_notes(&save_state.borrow(), target);
            for (id, name) in notes {
                match markdown::save_note(&ui, &save_state, id, false) {
                    Ok(true) => {}
                    result => {
                        ui.set_close_saving(false);
                        ui.invoke_confirm_close(false);
                        if let Err(e) = result {
                            markdown::error(format!("Не удалось сохранить «{name}». {e}"));
                        }
                        return;
                    }
                }
            }
            ui.set_close_saving(false);
            // A native dialog can pump window messages. Never discard newer changes.
            if !closing_notes(&save_state.borrow(), target).is_empty() {
                ui.invoke_confirm_close(false);
                return;
            }
            ui.invoke_confirm_close(true);
        });
        window.on_confirm_close(move |accepted| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_close_saving() {
                return;
            }
            if accepted
                && ui.get_close_note_count() > 0
                && matches!(*pending.borrow(), Some(CloseTarget::Window))
                && st
                    .borrow_mut()
                    .sessions_mut()
                    .any(|s| s.editor.at_risk() || s.context.at_risk())
            {
                // Markdown decisions cannot implicitly discard a PDF draft.
                confirm_closing(&ui, &pending, CloseTarget::Window);
                if !closing_notes(&st.borrow(), CloseTarget::Window).is_empty() {
                    ui.set_confirm_close_text(
                        format!(
                            "При выходе заметки будут закрыты без сохранения. {}",
                            ui.get_confirm_close_text()
                        )
                        .into(),
                    );
                }
                return;
            }
            ui.set_confirm_close_open(false);
            let target = pending.borrow_mut().take();
            if accepted {
                if matches!(target, Some(CloseTarget::Window)) && !library::confirm_exit() {
                    return;
                }
                let mut tabs = st.borrow_mut();
                match target {
                    Some(CloseTarget::Tab(id)) => {
                        if let Some(index) = tabs.index_for_generation(id) {
                            close_tab_now(&ui, &mut tabs, &visible, &tx, index);
                        }
                    }
                    Some(CloseTarget::Window) => {
                        let _ = tx.send(WorkerRequest::PreserveRecoveryOnExit);
                        *exit_reading.borrow_mut() =
                            Some(reading_session::Session::capture(&tabs, reading_enabled.get()).0);
                        tabs.capture_preferences();
                        let view = tabs.preferences.view;
                        while let Some(index) = tabs.active_index() {
                            close_tab_now(&ui, &mut tabs, &visible, &tx, index);
                        }
                        tabs.preferences.view = view;
                        let _ = ui.hide();
                    }
                    None => {}
                }
            } else {
                ui.invoke_focus_document();
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let visible = Arc::clone(&latest_visible);
        let move_ui = weak.clone();
        let move_state = Rc::clone(&st);
        window.on_move_tab(move |from, to| {
            if let (Some(ui), Ok(from), Ok(to)) = (
                move_ui.upgrade(),
                usize::try_from(from),
                usize::try_from(to),
            ) {
                let mut tabs = move_state.borrow_mut();
                if tabs.move_tab(from, to) {
                    show_tab_strip(&ui, &tabs);
                }
            }
        });
        window.on_select_tab(move |index| {
            if let Some(ui) = weak.upgrade()
                && let Ok(index) = usize::try_from(index)
            {
                ui.set_recent_open(false);
                select_tab(&ui, &mut st.borrow_mut(), &visible, index);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let tx = worker_tx.clone();
        let visible = Arc::clone(&latest_visible);
        let recent_ui = window.as_weak();
        window.on_show_recent(move || {
            if let Some(ui) = recent_ui.upgrade() {
                if ui.get_recent_open() {
                    ui.set_recent_open(false);
                    ui.invoke_focus_document();
                } else {
                    ui.invoke_dismiss_shell();
                    ui.set_context_open(false);
                    library::show(&ui);
                    ui.invoke_focus_recent();
                }
            }
        });
        let recent_ui = window.as_weak();
        window.on_forget_recent(move |path| {
            if let Some(ui) = recent_ui.upgrade() {
                library::forget(&path);
                library::show(&ui);
                ui.invoke_focus_recent();
            }
        });
        let recent_ui = window.as_weak();
        let recent_state = Rc::clone(&st);
        let recent_tx = tx.clone();
        let recent_visible = Arc::clone(&visible);
        window.on_open_recent(move |name| {
            let Some(ui) = recent_ui.upgrade() else {
                return;
            };
            let Some(path) = library::lookup(&name) else {
                return;
            };
            match path.metadata() {
                Ok(m) if m.is_file() => {
                    open_path(&ui, &recent_state, &recent_tx, &recent_visible, path);
                    ui.invoke_focus_document();
                }
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => ui.set_recent_error(
                    format!("Нет доступа к файлу.\n{}", win_path::display_path(&path)).into(),
                ),
                _ => ui.set_recent_error(
                    format!(
                        "Файла больше нет по этому пути.\n{}",
                        win_path::display_path(&path)
                    )
                    .into(),
                ),
            }
        });
        window.on_choose_file(move || {
            let files = FileDialog::new()
                .set_title("Открыть документ — Digamma")
                .add_filter(
                    "PDF, DjVu и Markdown",
                    &["pdf", "djvu", "djv", "md", "markdown"],
                )
                .add_filter("Markdown", &["md", "markdown"])
                .add_filter("PDF", &["pdf"])
                .add_filter("DjVu", &["djvu", "djv"])
                .pick_files();
            if let (Some(paths), Some(ui)) = (files, weak.upgrade()) {
                for path in paths {
                    open_path(&ui, &st, &tx, &visible, path);
                }
            }
        });
    }
    navigation::install(&window, &state);
    file_actions::install(&window, &state);
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_page_hover(move |x, y| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_hover_x(x);
            ui.set_hover_y(y);
            if let Some(s) = st.borrow_mut().active_mut() {
                let at = (ui.get_active_tool() == 0 && !s.editor.mode)
                    .then(|| pointer_on_page(s, &ui, (x, y), false))
                    .flatten();
                navigation::hover(s, &ui, at);
            }
        });
    }
    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        window.on_go_to_page(move |input| {
            if let Some(ui) = weak.upgrade()
                && let Some(session) = st.borrow_mut().active_mut()
            {
                let Ok(number) = input.trim().parse::<usize>() else {
                    ui.set_status_alert(true);
                    ui.set_status_text("Введите целый номер страницы".into());
                    return;
                };
                let max = session.count;
                if number == 0 || number > max {
                    ui.set_status_alert(true);
                    ui.set_status_text(format!("Введите число от 1 до {max}").into());
                    return;
                }
                if ui.get_status_alert() {
                    ui.set_status_alert(false);
                    ui.set_status_text(format!("Страница {number} из {max}").into());
                }
                if number != session.current_page {
                    navigation::record(session, &ui);
                }
                session.jump_to = Some(number - 1);
                session.jump_rect = None;
            }
        });
    }

    {
        let weak = window.as_weak();
        let st = Rc::clone(&state);
        let tx = worker_tx.clone();
        let visible = Arc::clone(&latest_visible);
        window.on_manage_pages(move |use_order| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(source) = st.borrow().active().map(|s| page_ops::source(s, use_order)) else {
                return;
            };
            let st = st.clone();
            let tx = tx.clone();
            let visible = visible.clone();
            let parent = weak.clone();
            let result = source.map_err(str::to_owned).and_then(|input| {
                page_ops::show(&ui, input, move |path| {
                    if let Some(main) = parent.upgrade() {
                        open_path(&main, &st, &tx, &visible, path);
                    }
                })
                .map_err(|e| e.to_string())
            });
            if let Err(message) = result {
                rfd::MessageDialog::new()
                    .set_title("Digamma · Страницы")
                    .set_description(message)
                    .show();
            }
        });
    }
    install_navigation(&window, Rc::clone(&state));
    install_inspector(&window, Rc::clone(&state));

    // Poll two MPSC channels from the Slint event thread. This avoids passing
    // non-Send Slint models into the document worker and avoids UI blocking.
    let weak_for_timer = window.as_weak();
    let st = Rc::clone(&state);
    let tx = worker_tx.clone();
    let newest = Arc::clone(&latest_visible);
    let thumbnail_jobs = Arc::clone(&thumbnail_mailbox);
    let preferences_io = Rc::clone(&preferences_runtime);
    let reading_tick = Rc::clone(&reading_io);
    let reading_on = Rc::clone(&reading_enabled);
    let reading_exit = Rc::clone(&exit_reading);
    let recovery_tick = Rc::clone(&recovery_state);
    let timer = Timer::default();
    // show() and zero-delay timers may run before Winit creates its window.
    // Retry briefly at startup, then leave all later user resizes alone.
    let mut initial_size_attempts = 10;
    let mut worker_lost = false;
    let requests = owner.clone();
    let mut next_request = Instant::now();
    let mut forwarded = std::collections::VecDeque::new();
    timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        let Some(ui) = weak_for_timer.upgrade() else {
            return;
        };
        if initial_size_attempts > 0 {
            initial_size_attempts -= 1;
            if settings_ui::restore_window(&ui, &st.borrow().preferences) {
                initial_size_attempts = 0;
            }
        }
        library_writer.poll(&ui);
        if let Some(path)=recovery_tick.borrow_mut().poll(&ui){open_path(&ui,&st,&tx,&newest,path);ui.invoke_focus_document();}
        ui.set_compact(ui.get_layout_width() < 1000.0);
        ui.set_edit_panel_limit((ui.get_layout_height() * 0.38).clamp(100.0, 250.0));
        let can_open = !ui.get_formula_open() && !ui.get_formula_mode() && !ui.get_md_photo_open()
            && !ui.get_desk_open()
            && !ui.get_md_switcher_open() && !ui.get_md_diff_open()
            && !ui.get_app_menu_open() && !ui.get_tab_menu_open() && !ui.get_about_open()
            && !ui.get_confirm_close_open()
            && !ui.get_note_open() && !ui.get_delete_note_open()
            && !ui.get_settings_open()
            && !ui.get_recovery_open();
        if let Some(queue) = &requests
            && forwarded.is_empty() && Instant::now() >= next_request
        {
            next_request = Instant::now() + Duration::from_millis(180);
            match queue.take() {
                Ok(Some(paths)) => {
                    ui.window().with_winit_window(|native| {
                        native.set_minimized(false);
                        native.focus_window();
                    });
                    forwarded.extend(paths);
                }
                Ok(None) => {}
                Err(_) => {
                    next_request = Instant::now() + Duration::from_secs(5);
                    ui.set_status_alert(true);
                    ui.set_status_text("Не удалось получить файлы из другого запуска Digamma.".into());
                }
            }
        }
        if can_open && let Some(path) = forwarded.pop_front() {
            open_path(&ui, &st, &tx, &newest, path);
        }
        // Winit emits one event per file. Open the first supported file in the batch.
        let mut dropped = drop_rx.try_iter();
        if let Some(path) = dropped.find(|path| is_document_path(path)) && can_open
        {
            dropped.for_each(drop);
            open_path(&ui, &st, &tx, &newest, path);
        }
        if ui.get_md_diff_open() {
            markdown::poll_diff(&ui, &st);
        }
        markdown::refresh_links(&ui, &mut st.borrow_mut());
        if record_reading {
            markdown::drafts::tick(&ui, &mut st.borrow_mut());
        }
        split_view::tick(&ui, &mut st.borrow_mut(), &tx, &newest);
        if ui.get_split()
            && let Some(n) = st.borrow_mut().shown_note_mut().and_then(|s| s.markdown.as_mut())
        {
            n.tick(&ui);
        }
        if let Some(session) = st.borrow_mut().active_mut() {
            if let Some(note) = &mut session.markdown {
                note.tick(&ui);
                note.tick_find(&ui, &mut session.search);
            }
            else {
            fit_side_panels(&ui, session);
            autoscroll_selection(session, &ui);
            update_viewport(session, &ui, &tx, &newest);
            djvu_ocr::poll(session, &ui);
            ocr_ui::poll(session, &ui);
            update_selection(session, &ui, &tx);
            markdown::desk::citation::restore(&ui, session);
            update_thumbnails(session, &ui, &tx, &thumbnail_jobs);
            update_outline(session, &ui, &tx);
            update_inspector(session, &ui, &tx);
            context_menu::poll(&ui, session, &tx);
            }
        }
        {
            let mut tabs = st.borrow_mut();
            tabs.capture_preferences();
            if initial_size_attempts == 0 {
                settings_ui::capture_window(&ui, &mut tabs.preferences);
            }
            let mut runtime = preferences_io.borrow_mut();
            runtime.tick(&tabs.preferences, Instant::now());
            let mut reading=reading_tick.borrow_mut();
            let omitted=if record_reading && reading_exit.borrow().is_none() {
                let (snapshot,omitted)=reading_session::Session::capture(&tabs,reading_on.get());
                reading.tick(&snapshot,Instant::now());
                omitted
            }else{0};
            ui.set_settings_attention(runtime.attention || reading.attention || omitted>0);
            ui.set_settings_notice(
                if ui.get_settings_open() && !ui.get_settings_valid() {
                    "Введите целый масштаб от 50 до 200%.".to_owned()
                } else {
                    format!("{} {}{}",runtime.notice,reading.notice,if omitted>0 {format!(" Не включено вкладок в сеанс: {omitted} (лимит 32, путь до 4096 байт).") }else{String::new()})
                }
                .into(),
            );
        }
        {
            let mut tabs = st.borrow_mut();
            let active_generation = tabs.active().map(|session| session.generation);
            for session in tabs.sessions_mut() {
                if session.count > 0
                    && session
                        .search
                        .ready_at
                        .is_some_and(|at| Instant::now() >= at)
                {
                    session.search.ready_at = None;
                    if tx
                        .send(WorkerRequest::Search {
                            ocr: session.selection.ocr.clone(),
                            key: session.key().expect("opened document identity"),
                            revision: session.search.revision,
                            query: session.search.query.clone(),
                            total: session.count,
                            cancelled: Arc::clone(&session.search.cancelled),
                        })
                        .is_err()
                    {
                        session.search.running = false;
                        session.search.fatal = Some("Поток поиска недоступен".into());
                        if active_generation == Some(session.generation) {
                            show_search(&ui, &session.search);
                        }
                    }
                }
            }
        }
        // Avoid doing unbounded work in the UI thread during large result bursts.
        let poll_started = Instant::now();
        for _ in 0..32 {
            if poll_started.elapsed() > Duration::from_millis(6) {
                break;
            }
            let message = match result_rx.try_recv() {
                Ok(message) => message,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if !std::mem::replace(&mut worker_lost, true) {
                        rfd::MessageDialog::new()
                            .set_title("Digamma")
                            .set_description("Обработчик PDF и DjVu остановился. Сохраните заметки Markdown (Ctrl+S) и перезапустите Digamma. Проверьте раздел «Восстановление PDF» для подтверждённых правок.")
                            .set_level(rfd::MessageLevel::Error)
                            .show();
                    }
                    break;
                }
            };
            let mut tabs = st.borrow_mut();
            let generation = message.generation();
            let secondary = tabs.comparison().is_some_and(|c| c.generation == generation);
            let active = tabs
                .active()
                .is_some_and(|session| session.generation == generation);
            let Some(s) = tabs.session_mut(generation) else {
                continue;
            };
            if !s.accept_response(&message) {
                continue;
            }
            match message {
                WorkerResponse::Committed { .. } => {
                    if active {
                        show_selection(&ui, &s.selection);
                        show_search(&ui, &s.search);
                        // Preserve the signature pen across strokes on this tab only.
                        let signing = ui.get_active_tool() == 11;
                        show_session(&ui, s);
                        if signing { ui.set_active_tool(11); }
                        update_viewport(s, &ui, &tx, &newest);
                        update_selection(s, &ui, &tx);
                        update_thumbnails(s, &ui, &tx, &thumbnail_jobs);
                        update_outline(s, &ui, &tx);
                        update_inspector(s, &ui, &tx);
                    }
                }
                WorkerResponse::Stale { .. } => {}
                WorkerResponse::Properties {
                    revision, result, ..
                } => {
                    if s.inspector.properties.accept(revision, result) {
                        s.inspector.dirty = true;
                    }
                }
                WorkerResponse::Comments {
                    revision, result, ..
                } => {
                    if s.inspector.scan.accept(revision, s.count, result) {
                        s.inspector.dirty = true;
                    }
                }
                WorkerResponse::Outline {
                    revision, result, ..
                } => {
                    s.outline.accept(revision, result);
                }
                WorkerResponse::Thumbnail { ticket, result, .. } => {
                    if !active {
                        continue;
                    }
                    let result = result.and_then(|page| {
                        if page.width != ticket.size.width
                            || page.height != ticket.size.height
                            || page.rgba.len() != page.width as usize * page.height as usize * 4
                        {
                            Err("Неверный размер миниатюры".into())
                        } else {
                            Ok(page)
                        }
                    });
                    match result {
                        Ok(page) => {
                            let Some(evicted) = s.thumbnails.accept(ticket) else {
                                continue;
                            };
                            for index in evicted {
                                clear_thumbnail(&s.pages, index);
                            }
                            if let Some(row) = s.pages.row_data(ticket.page) {
                                let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                                    &page.rgba,
                                    page.width,
                                    page.height,
                                );
                                s.pages.set_row_data(
                                    ticket.page,
                                    PdfPageRow {
                                        thumbnail: Image::from_rgba8(pixels),
                                        thumbnail_loaded: true,
                                        thumbnail_error: Default::default(),
                                        ..row
                                    },
                                );
                            }
                        }
                        Err(error) => {
                            if s.thumbnails.fail(ticket)
                                && let Some(row) = s.pages.row_data(ticket.page)
                            {
                                s.pages.set_row_data(
                                    ticket.page,
                                    PdfPageRow {
                                        thumbnail: Image::default(),
                                        thumbnail_loaded: false,
                                        thumbnail_error: error
                                            .chars()
                                            .take(180)
                                            .collect::<String>()
                                            .into(),
                                        ..row
                                    },
                                );
                            }
                        }
                    }
                }
                WorkerResponse::SelectionLayout {
                    index,
                    ticket,
                    result,
                    links,
                    ..
                } => {
                    let accepted = s.selection.accept(index, ticket, result);
                    if accepted {
                        s.selection.links.insert(index, links);
                    }
                    if accepted && active {
                        update_selection(s, &ui, &tx);
                        paint_selection(&ui, s);
                        // A late layout can put text under the parked pointer.
                        refresh_hover(s, &ui);
                    }
                }
                WorkerResponse::Copied {
                    revision, result, ..
                } => {
                    if active && s.selection.copying && s.selection.revision == revision {
                        s.selection.copying = false;
                        let result = result.and_then(|text| {
                            let count = text.chars().count();
                            arboard::Clipboard::new()
                                .and_then(|mut clipboard| clipboard.set_text(text))
                                .map_err(|_| {
                                    "Не удалось открыть буфер обмена. Повторите Ctrl+C.".to_string()
                                })?;
                            Ok(count)
                        });
                        s.selection.message = match result {
                            Ok(count) => format!("Скопировано символов: {count}"),
                            Err(error) => error,
                        };
                        show_selection(&ui, &s.selection);
                    }
                }
                WorkerResponse::Search { update, .. } => {
                    let previous_hits = s.search.hits.len();
                    let first = s.search.apply(update);
                    append_search_highlights(s, previous_hits);
                    if active {
                        if first && s.search.visible {
                            s.reveal_search_hit();
                        }
                        show_search(&ui, &s.search);
                    }
                }
                WorkerResponse::Skipped { index, request, .. } => {
                    finish_pending(s, index, request);
                }
                WorkerResponse::RenderFailed {
                    index,
                    request,
                    message,
                    ..
                } => {
                    let current = s.pending.get(&index) == Some(&request);
                    record_render_failure(s, index, request, &message);
                    if active && current {
                        ui.set_status_alert(true);
                        ui.set_status_text(message.into());
                    }
                }
                WorkerResponse::Opened { format, sizes, .. } => {
                    if !s.restored_on_startup {library::remember(&s.path);}
                    s.restored_on_startup=false;
                    let count = sizes.len();
                    s.count = count;
                    s.format = Some(format);
                    s.pages = ModelRc::new(VecModel::from(
                        sizes
                            .into_iter()
                            .enumerate()
                            .map(|(index, size)| blank_row(index, size))
                            .collect::<Vec<_>>(),
                    ));
                    ocr_ui::restore(s);
                    if active {
                        show_session(&ui, s);
                        update_viewport(s, &ui, &tx, &newest);
                    }
                }
                WorkerResponse::Rendered {
                    index,
                    request,
                    page,
                    ..
                } => {
                    if !finish_pending(s, index, request) || !(active || secondary) || !s.visible.contains(&index)
                    {
                        continue;
                    }
                    let Some(row) = s.pages.row_data(index) else {
                        continue;
                    };
                    let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                        &page.rgba,
                        page.width,
                        page.height,
                    );
                    s.pages.set_row_data(
                        index,
                        PdfPageRow {
                            bitmap: Image::from_rgba8(pixels),
                            loaded: true,
                            raster_width: page.width as i32,
                            raster_height: page.height as i32,
                            error: Default::default(),
                            ..row
                        },
                    );
                    s.cache.insert(index, page.rgba.len());
                    s.failed_rasters.remove(&index);
                    trim_cache(s);
                    s.first_raster_ready = true;
                    if secondary {
                        continue;
                    }
                    if !reports_frames && let Some(started) = s.open_started.take() {
                        s.open_timing = format!(
                            "{}: {:.0} мс",
                            s.first_raster_label(),
                            started.elapsed().as_secs_f64() * 1000.0
                        )
                        .into();
                        ui.set_open_timing(s.open_timing.clone());
                    }
                    ui.set_status_alert(false);
                    ui.set_status_text(
                        format!(
                            "{} страниц · рендер страницы {}: {:.0} мс · кеш {:.1} МиБ",
                            s.count,
                            index + 1,
                            page.elapsed.as_secs_f64() * 1000.0,
                            s.cache.bytes() as f64 / (1024.0 * 1024.0),
                        )
                        .into(),
                    );
                }
                WorkerResponse::DocumentFailed { .. } => {
                    // The worker has discarded just this reader. Reopening is
                    // an explicit user action with a fresh ticket and identity.
                    let mut failed = DocumentSession::open(s.path.clone(), s.generation);
                    failed.version.close();
                    settings::View::capture(s).apply(&mut failed);
                    failed.reading_restore = Some(reading_session::Anchor::capture(s));
                    failed.side_note = s.side_note;
                    failed.open_error = Some(if s.format == Some(DocumentFormat::Pdf) {
                        "Сбой вкладки. Проверьте «Восстановление PDF» и сохранённые копии. Открыть заново — Ctrl+O.".into()
                    } else {
                        "Сбой вкладки. Откройте книгу заново через Ctrl+O.".into()
                    });
                    *s = failed;
                    if active {
                        show_active_tab(&ui, &tabs, &newest);
                    } else {
                        show_tab_strip(&ui, &tabs);
                    }
                }
                WorkerResponse::OpenFailed { message, .. } => {
                    s.format = None;
                    s.open_error = Some(message.clone());
                    if active {
                        ui.set_is_djvu(false);
                        ui.set_open_error(message.as_str().into());
                        ui.set_busy(false);
                        ui.set_status_text(message.into());
                    }
                }
            }
        }
        {
            let mut tabs = st.borrow_mut();
            let active_id = tabs.active().map(|s| s.generation);
            let mut changed = false;
            for s in tabs.sessions_mut() {
                let Some(key) = s.key() else {
                    continue;
                };
                let active = active_id == Some(s.generation);
                let editable = s.editor.can_edit_text();
                changed |= s.editor.poll(key, &mut s.version.guard, active, &tx);
                if active {s.editor.live_tick(key,&mut s.version.guard,&tx);}
                if active {
                    edit_ui::show(&ui, s);
                    if !editable && s.editor.can_edit_text() && !ui.get_confirm_close_open()
                        && !ui.get_app_menu_open() && !ui.get_tab_menu_open() && !ui.get_about_open() {
                        ui.invoke_focus_edit_field();
                    }
                }
            }
            if changed {
                show_tab_strip(&ui, &tabs);
            }
            tabs.advance_restore(&tx, reports_frames);
        }
    });

    window.show()?;
    #[cfg(windows)]
    if !markdown::drafts::install_session_end(&window, &state) {
        window.set_status_alert(true);
        window.set_status_text(
            "Windows не сообщит о завершении сеанса. Сохраняйте заметки через Ctrl+S.".into(),
        );
    }
    if record_reading && reading_boot.enabled {
        let mut active = None;
        let mut missing_notes = 0;
        for (i, bookmark) in reading_boot.tabs.iter().enumerate() {
            let path = Path::new(&bookmark.path);
            if markdown::supported(path)
                && markdown::open(&window, &state, &latest_visible, Some(path.into())).is_err()
            {
                missing_notes += 1;
                continue;
            }
            let index = state.borrow_mut().restore_tab(bookmark);
            if Some(i) == reading_boot.active {
                active = Some(index);
            }
        }
        let mut tabs = state.borrow_mut();
        if tabs.len() > 0 {
            tabs.select(active.unwrap_or(0));
            tabs.advance_restore(&worker_tx, reports_frames);
        }
        show_active_tab(&window, &tabs, &latest_visible);
        if missing_notes > 0 {
            window.set_status_alert(true);
            window.set_status_text(
                format!("Не удалось открыть заметки Markdown ({missing_notes})").into(),
            );
        }
    }
    for path in requested {
        open_path(&window, &state, &worker_tx, &latest_visible, path);
    }
    if record_reading {
        markdown::drafts::restore(&window, &mut state.borrow_mut(), &latest_visible);
    }
    recovery_state.borrow_mut().poll(&window);
    if window.get_recovery_count() > 0 {
        window.invoke_open_recovery();
    }
    slint::run_event_loop()?;
    drop(timer);
    preferences_runtime
        .borrow_mut()
        .finish(&state.borrow().preferences);
    let reading_final = if record_reading {
        exit_reading.borrow_mut().take().unwrap_or_else(|| {
            reading_session::Session::capture(&state.borrow(), reading_enabled.get()).0
        })
    } else {
        reading_boot
    };
    reading_io.borrow_mut().finish(&reading_final);
    let _ = worker_tx.send(WorkerRequest::Stop);
    let _ = document_thread.join();
    recovery_io.finish();
    Ok(())
}
