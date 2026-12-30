//! A second view on an existing tab, never a second file handle or editor.
//! Activating the pinned tab exchanges panes through normal tab selection.
use crate::{AppWindow, DocumentSession, RenderViewport, TabManager, WorkerRequest, ZoomMode};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{cell::RefCell, rc::Rc, sync::mpsc};

pub fn install(window: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = window.as_weak();
    let state = Rc::clone(tabs);
    window.on_compare_tab(move |index, mode| {
        let Some(ui) = weak.upgrade() else { return };
        if mode != 0 && state.borrow().len() == 1 {
            // Reuse the normal file chooser and open guards. The original tab
            // stays on the left even when the new document opened active.
            ui.invoke_choose_file();
            if state.borrow().len() < 2 {
                return;
            }
            ui.invoke_select_tab(index);
        }
        let mut tabs = state.borrow_mut();
        if mode == 0 {
            tabs.end_comparison();
        } else if let Ok(index) = usize::try_from(index) {
            if !tabs.compare(index) {
                return;
            }
        } else {
            return;
        }
        ui.set_recent_open(false);
        ui.set_context_open(false);
        ui.set_palette_open(false);
        crate::show_tab_strip(&ui, &tabs);
    });

    let weak = window.as_weak();
    let state = Rc::clone(tabs);
    window.on_compare_jump(move |step| {
        let mut tabs = state.borrow_mut();
        if let Some(view) = tabs.comparison()
            && let Some(s) = tabs.session_mut(view.generation)
            && s.markdown.is_none()
            && s.count > 0
        {
            let from = s.jump_to.unwrap_or(s.current_page.saturating_sub(1));
            s.jump_to = Some(from.saturating_add_signed(step as isize).min(s.count - 1));
        }
    });
    let state = Rc::clone(tabs);
    window.on_compare_fit(move || {
        let mut tabs = state.borrow_mut();
        if let Some(view) = tabs.comparison()
            && let Some(s) = tabs.session_mut(view.generation)
            && s.markdown.is_none()
        {
            s.zoom_mode = ZoomMode::FitPage;
        }
    });
    let state = Rc::clone(tabs);
    window.on_compare_zoom(move |steps| {
        let mut tabs = state.borrow_mut();
        let Some(ui) = weak.upgrade() else { return };
        let Some(view) = tabs.comparison() else {
            return;
        };
        let Some(session) = tabs.session_mut(view.generation) else {
            return;
        };
        if steps == 0 && session.markdown.is_none() {
            session.zoom_mode = ZoomMode::FitWidth;
        } else {
            session.zoom_mode = ZoomMode::Manual;
            session.zoom_percent = if steps == 0 {
                100
            } else {
                (session.zoom_percent + 25 * steps).clamp(50, 200)
            };
        }
        ui.set_compare_percent(session.zoom_percent);
    });
}

pub fn sync(ui: &AppWindow, tabs: &TabManager) {
    let index = tabs
        .comparison()
        .and_then(|view| tabs.index_for_generation(view.generation));
    ui.set_compare_index(index.map_or(-1, |i| i as i32));
    let Some(s) = index.and_then(|i| tabs.session_at(i)) else {
        if !ui.get_compare_key().is_empty() {
            ui.set_compare_key(Default::default());
            ui.set_compare_count(0);
            ui.set_compare_pages(ModelRc::default());
            ui.set_compare_placements(ModelRc::default());
        }
        return;
    };
    ui.set_compare_page(s.current_page as i32);
    ui.set_compare_zoom_mode(s.zoom_mode);
    ui.set_compare_markdown(s.markdown.is_some());
    ui.set_compare_percent(s.zoom_percent);
    let key = s.generation.to_string();
    if ui.get_compare_key() != key.as_str() {
        ui.set_compare_key(key.into());
        ui.set_compare_count(0);
        show_layout(ui, s);
        ui.set_compare_x(s.scroll_x);
        ui.set_compare_y(-s.scroll_top);
        ui.set_compare_first(s.visible.start as i32);
        ui.set_compare_count(s.visible.len() as i32);
    }
}

pub fn show_layout(ui: &AppWindow, s: &DocumentSession) {
    ui.set_compare_pages(s.pages.clone());
    ui.set_compare_placements(ModelRc::new(VecModel::from(s.layout.pages.clone())));
    ui.set_compare_doc_width(s.layout.width);
    ui.set_compare_doc_height(s.layout.height);
}

pub fn tick(
    ui: &AppWindow,
    tabs: &mut TabManager,
    sender: &mpsc::Sender<WorkerRequest>,
    visible: &RenderViewport,
) {
    if let Some(view) = tabs.comparison()
        && let Some(s) = tabs.session_mut(view.generation)
    {
        if let Some(note) = &mut s.markdown {
            note.flush_preview(ui);
        } else if s.count > 0 {
            crate::update_pane(s, ui, sender, visible, true);
            if ui.get_compare_page() != s.current_page as i32 {
                ui.set_compare_page(s.current_page as i32);
            }
            if ui.get_compare_zoom_mode() != s.zoom_mode {
                ui.set_compare_zoom_mode(s.zoom_mode);
            }
            return;
        } else {
            ui.set_compare_notice(
                s.open_error
                    .as_deref()
                    .unwrap_or("Читаем структуру документа…")
                    .into(),
            );
        }
    }
    visible.secondary.lock().unwrap().take();
}
