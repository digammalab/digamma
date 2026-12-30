//! Preferences bridge: only view defaults and normal window geometry, no edits.
use crate::{
    AppWindow, ZoomMode,
    document_session::DocumentSession,
    settings::{Placement, Preferences, View},
    ui_layout,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel, winit_030::WinitWindowAccessor};

impl View {
    pub fn capture(s: &DocumentSession) -> Self {
        Self {
            zoom: match s.zoom_mode {
                ZoomMode::Manual => 0,
                ZoomMode::FitWidth => 1,
                ZoomMode::FitPage => 2,
            },
            percent: s.zoom_percent.clamp(50, 200) as u16,
            navigation_open: s.thumbnails.open,
            outline: s.outline.showing,
            inspector_open: s.inspector.open,
            comments: s.inspector.comments,
        }
    }
    pub fn apply(self, s: &mut DocumentSession) {
        s.zoom_mode = match self.zoom {
            1 => ZoomMode::FitWidth,
            2 => ZoomMode::FitPage,
            _ => ZoomMode::Manual,
        };
        s.zoom_percent = i32::from(self.percent);
        s.thumbnails.open = self.navigation_open;
        s.outline.showing = self.outline;
        s.inspector.open = self.inspector_open;
        s.inspector.comments = self.comments;
    }
}
pub fn show(ui: &AppWindow, p: &Preferences) {
    pick_fonts(ui, &p.md_read_font, &p.md_edit_font);
    ui.set_settings_read_size(i32::from(p.md_read_size) - 12);
    ui.set_settings_edit_size(i32::from(p.md_edit_size) - 12);
    ui.set_settings_md_color(i32::from(p.md_text_color));
    ui.set_settings_md_recover_drafts(p.md_recover_drafts);
    ui.set_settings_dark(p.dark);
    ui.set_settings_tab_size(i32::from(p.tab_size));
    ui.set_settings_accent(i32::from(p.accent));
    ui.set_settings_remember_window(p.remember_window);
    ui.set_settings_zoom(i32::from(p.view.zoom));
    ui.set_settings_percent(p.view.percent.to_string().into());
    ui.set_settings_navigation(p.view.navigation_open);
    ui.set_settings_outline(p.view.outline);
    ui.set_settings_inspector(p.view.inspector_open);
    ui.set_settings_comments(p.view.comments);
    ui.set_settings_valid(true);
}
pub fn read(ui: &AppWindow, p: &Preferences) -> Option<Preferences> {
    let mut p = p.clone();
    if ui.get_md_fonts().row_count() > 1 {
        let font = |index: i32| {
            if index == 0 {
                Some(String::new())
            } else {
                ui.get_md_fonts()
                    .row_data(index as usize)
                    .map(|name| name.to_string())
            }
        };
        p.md_read_font = font(ui.get_settings_read_font())?;
        p.md_edit_font = font(ui.get_settings_edit_font())?;
    }
    p.md_read_size = u8::try_from(ui.get_settings_read_size() + 12).ok()?;
    p.md_edit_size = u8::try_from(ui.get_settings_edit_size() + 12).ok()?;
    p.md_text_color = u8::try_from(ui.get_settings_md_color()).ok()?;
    p.md_recover_drafts = ui.get_settings_md_recover_drafts();
    p.dark = ui.get_settings_dark();
    p.tab_size = u8::try_from(ui.get_settings_tab_size()).ok()?;
    p.accent = u8::try_from(ui.get_settings_accent()).ok()?;
    p.remember_window = ui.get_settings_remember_window();
    p.view.zoom = u8::try_from(ui.get_settings_zoom())
        .ok()
        .filter(|n| *n <= 2)?;
    if p.view.zoom == 0 {
        p.view.percent = ui
            .get_settings_percent()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|n| (50..=200).contains(n))?;
    }
    p.view.navigation_open = ui.get_settings_navigation();
    p.view.outline = ui.get_settings_outline();
    p.view.inspector_open = ui.get_settings_inspector();
    p.view.comments = ui.get_settings_comments();
    p.valid().then_some(p)
}
pub fn capture_window(ui: &AppWindow, p: &mut Preferences) {
    if !p.remember_window || ui.get_reading_fullscreen() || ui.window().is_fullscreen() {
        return;
    }
    if let Some((maximized, placement)) = ui
        .window()
        .with_winit_window(|native| {
            if native.is_minimized() == Some(true) {
                return None;
            }
            let maximized = native.is_maximized();
            let placement = if !maximized {
                native.outer_position().ok().map(|pos| {
                    let size = ui.window().size();
                    let scale = ui.window().scale_factor();
                    Placement {
                        width: (size.width as f32 / scale).round() as u32,
                        height: (size.height as f32 / scale).round() as u32,
                        x: pos.x,
                        y: pos.y,
                    }
                })
            } else {
                None
            };
            Some((maximized, placement))
        })
        .flatten()
    {
        p.maximized = maximized;
        if let Some(placement) = placement {
            let mut check = p.clone();
            check.placement = Some(placement);
            if check.valid() {
                p.placement = Some(placement);
            }
        }
    }
}
pub fn restore_window(ui: &AppWindow, p: &Preferences) -> bool {
    ui.window()
        .with_winit_window(|native| {
            let placement = p.remember_window.then_some(p.placement).flatten();
            let monitor = placement
                .and_then(|p| {
                    native.available_monitors().find(|m| {
                        let o = m.position();
                        let s = m.size();
                        i64::from(p.x) >= i64::from(o.x)
                            && i64::from(p.y) >= i64::from(o.y)
                            && i64::from(p.x) < i64::from(o.x) + i64::from(s.width)
                            && i64::from(p.y) < i64::from(o.y) + i64::from(s.height)
                    })
                })
                .or_else(|| native.current_monitor())?;
            let monitor_size = monitor.size();
            let origin = monitor.position();
            let scale = ui_layout::restore_scale(
                monitor.scale_factor(),
                ui.window().scale_factor(),
                std::env::var("SLINT_SCALE_FACTOR")
                    .ok()
                    .and_then(|s| s.parse::<f32>().ok())
                    .is_some_and(|s| s.is_finite() && s > 0.0),
            );
            let logical = if let Some(p) = placement {
                ui_layout::restored_size(
                    (p.width, p.height),
                    (monitor_size.width, monitor_size.height),
                    scale,
                )?
            } else {
                let (w, h) =
                    ui_layout::startup_size(monitor_size.width, monitor_size.height, scale)?;
                (w.round() as u32, h.round() as u32)
            };
            let size = slint::PhysicalSize::new(
                (logical.0 as f32 * scale).round() as u32,
                (logical.1 as f32 * scale).round() as u32,
            );
            let origin = (origin.x, origin.y);
            let monitor = (monitor_size.width, monitor_size.height);
            let client = (size.width, size.height);
            let (x, y) = if let Some(p) = placement {
                ui_layout::restored_position((p.x, p.y), origin, monitor, client, scale)
            } else {
                ui_layout::startup_position(origin, monitor, client, scale)
            };
            native.set_maximized(false);
            ui.window().set_position(slint::PhysicalPosition::new(x, y));
            // Moving to a different display can itself resize the window.
            ui.window().set_size(size);
            if p.remember_window && p.maximized {
                native.set_maximized(true);
            }
            Some(())
        })
        .flatten()
        .is_some()
}

pub fn apply_fonts(ui: &AppWindow, p: &Preferences) {
    ui.set_saved_md_color(i32::from(p.md_text_color));
    ui.set_md_read_size(i32::from(p.md_read_size));
    ui.set_md_edit_size(i32::from(p.md_edit_size));
    ui.set_md_read_font(p.md_read_font.as_str().into());
    ui.set_md_edit_font(p.md_edit_font.as_str().into());
}
fn pick_fonts(ui: &AppWindow, read: &str, edit: &str) {
    let index = |name: &str| {
        ui.get_md_fonts()
            .iter()
            .position(|f| f.as_str() == name)
            .unwrap_or(0) as i32
    };
    ui.set_settings_read_font(index(read));
    ui.set_settings_edit_font(index(edit));
}
/// Enumerate installed families only on demand. No font models in document tabs.
pub fn load_fonts(ui: &AppWindow) {
    if ui.get_md_fonts().row_count() != 0 {
        return;
    }
    ui.set_md_fonts(ModelRc::new(VecModel::from(vec!["Загрузка…".into()])));
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new()
        .name("note-fonts".into())
        .spawn(move || {
            let mut db = resvg::usvg::fontdb::Database::new();
            db.load_system_fonts();
            let families: std::collections::BTreeSet<_> = db
                .faces()
                .filter_map(|f| f.families.first().map(|(name, _)| name.clone()))
                .filter(|name| {
                    !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
                })
                .collect();
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let fonts = std::iter::once("Системный".into())
                    .chain(families.into_iter().map(slint::SharedString::from))
                    .collect::<Vec<_>>();
                ui.set_md_fonts(ModelRc::new(VecModel::from(fonts)));
                pick_fonts(&ui, &ui.get_md_read_font(), &ui.get_md_edit_font());
            });
        });
}
