//! Clickable PDF links and per-tab Back/Forward history.
use crate::{
    AppWindow, TabManager, document_reader::LinkTarget, document_session::DocumentSession,
};
use slint::ComponentHandle;
use std::{cell::RefCell, rc::Rc};

const HISTORY_LIMIT: usize = 100;
const MAX_URL_BYTES: usize = 2048;
/// Show a little of what precedes a link destination.
const HEADROOM: f32 = 0.02;

/// A scroll position that survives zoom changes: page plus a fraction of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub page: usize,
    pub offset: f32,
    pub scroll_x: Option<f32>,
}

#[derive(Default)]
pub struct Nav {
    back: Vec<Spot>,
    forward: Vec<Spot>,
    /// Exact position for the pending `jump_to`, taken by the viewport update.
    pub target: Option<Spot>,
    /// Pointer position of a button press that may turn into a link click.
    pub press: Option<(f32, f32)>,
    /// External address awaiting confirmation.
    pub confirm: Option<String>,
}

impl Nav {
    fn record(&mut self, here: Spot) {
        self.confirm = None;
        self.forward.clear();
        if self.back.last() != Some(&here) {
            self.back.push(here);
            if self.back.len() > HISTORY_LIMIT {
                self.back.remove(0);
            }
        }
    }

    fn step(&mut self, here: Spot, backwards: bool) -> Option<Spot> {
        let (from, to) = if backwards {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        let spot = from.pop()?;
        to.push(here);
        Some(spot)
    }
}

fn here(session: &DocumentSession, scroll_x: f32) -> Option<Spot> {
    let pages = &session.layout.pages;
    let page = pages
        .partition_point(|p| p.y + p.height <= session.scroll_top)
        .min(pages.len().checked_sub(1)?);
    let placement = &pages[page];
    Some(Spot {
        page,
        offset: (session.scroll_top - placement.y) / placement.height.max(1.0),
        scroll_x: Some(scroll_x),
    })
}

/// Remember the current position before jumping somewhere else.
pub fn record(session: &mut DocumentSession, ui: &AppWindow) {
    if let Some(spot) = here(session, ui.get_scroll_x()) {
        session.nav.record(spot);
    }
}

fn go(session: &mut DocumentSession, ui: &AppWindow, backwards: bool) {
    let Some(current) = here(session, ui.get_scroll_x()) else {
        return;
    };
    session.nav.back.retain(|spot| spot.page < session.count);
    session.nav.forward.retain(|spot| spot.page < session.count);
    if let Some(spot) = session.nav.step(current, backwards)
        && spot.page < session.count
    {
        session.jump_to = Some(spot.page);
        session.jump_rect = None;
        session.nav.target = Some(spot);
    }
}

fn link_at(session: &DocumentSession, page: usize, x: f32, y: f32) -> Option<&LinkTarget> {
    session
        .selection
        .links
        .get(&page)?
        .iter()
        // Later annotations are painted on top.
        .rev()
        .find(|link| {
            let r = link.rect;
            x >= r.x && x <= r.x + r.width && y >= r.y && y <= r.y + r.height
        })
        .map(|link| &link.target)
}

/// Only plain web and mail addresses may leave the program.
pub fn safe_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    url.len() <= MAX_URL_BYTES
        && ["http://", "https://", "mailto:"]
            .iter()
            .any(|scheme| lower.starts_with(scheme) && lower.len() > scheme.len())
        && !url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '"')
}

/// Follows the link under a normalized page point. False when there is none.
pub fn click(session: &mut DocumentSession, ui: &AppWindow, page: usize, x: f32, y: f32) -> bool {
    let Some(target) = link_at(session, page, x, y).cloned() else {
        return false;
    };
    match target {
        LinkTarget::Page { page, top } if page < session.count => {
            record(session, ui);
            session.jump_to = Some(page);
            session.jump_rect = None;
            session.nav.target = top.map(|top| Spot {
                page,
                offset: (top - HEADROOM).max(0.0),
                scroll_x: None,
            });
        }
        LinkTarget::Page { .. } => return false,
        LinkTarget::Uri(url) => session.nav.confirm = safe_url(&url).then_some(url),
    }
    show(ui, session);
    true
}

pub fn hover(session: &DocumentSession, ui: &AppWindow, at: Option<(usize, f32, f32, f32, f32)>) {
    ui.set_over_link(at.is_some_and(|(page, x, y, ..)| link_at(session, page, x, y).is_some()));
    // The selection tool shows the text beam only where text can actually be
    // picked, so an empty scan page keeps the plain arrow cursor.
    ui.set_hover_text(at.is_some_and(|(page, x, y, width, height)| {
        session
            .selection
            .layouts
            .get(&page)
            .and_then(|result| result.as_ref().ok())
            .and_then(Option::as_ref)
            .is_some_and(|layout| {
                crate::text_selection::hit_test(layout, x, y, width, height, false).is_some()
            })
    }));
}

pub fn show(ui: &AppWindow, session: &DocumentSession) {
    ui.set_can_back(session.nav.back.iter().any(|s| s.page < session.count));
    ui.set_can_forward(session.nav.forward.iter().any(|s| s.page < session.count));
    ui.set_external_link(session.nav.confirm.as_deref().unwrap_or_default().into());
}

fn open_external(url: &str) -> std::io::Result<()> {
    // No shell is involved, so the address is never interpreted as a command.
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    };
    #[cfg(not(windows))]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(url).spawn().map(drop)
}

pub fn install(window: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = window.as_weak();
    let state = tabs.clone();
    window.on_history_step(move |backwards| {
        if let Some(ui) = weak.upgrade()
            && let Some(session) = state.borrow_mut().active_mut()
        {
            go(session, &ui, backwards);
            show(&ui, session);
            ui.invoke_focus_document();
        }
    });
    let weak = window.as_weak();
    let state = tabs.clone();
    window.on_external_answer(move |open| {
        if let Some(ui) = weak.upgrade()
            && let Some(session) = state.borrow_mut().active_mut()
        {
            if let Some(url) = session.nav.confirm.take()
                && open
                && safe_url(&url)
                && let Err(error) = open_external(&url)
            {
                ui.set_status_alert(true);
                ui.set_status_text(format!("Не удалось открыть ссылку: {error}").into());
            }
            show(&ui, session);
        }
    });
}
