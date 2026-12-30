//! Read-only projections of the active document's comments. Never store a filtered row number.
use crate::{
    AppWindow, DjNote, DocumentFormat, DocumentSession, MarginCard, SelectionRect, TabManager,
    document_reader::TextRect, inspector, page_layout, review_authors, reviewer_color,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{cell::RefCell, rc::Rc};

const CARD: f32 = 98.;
const BADGE: f32 = 32.;
const GAP: f32 = 8.;

#[derive(Default)]
pub(crate) struct State {
    pub enabled: bool,
    last: Option<Layout>,
}

impl State {
    pub fn invalidate(&mut self) {
        self.last = None;
    }
}

#[derive(PartialEq)]
struct Layout {
    sheets: Vec<Sheet>,
    compact: bool,
    records: usize,
    filter: usize,
    selected: Option<usize>,
    local: Option<ModelRc<DjNote>>,
}

#[derive(PartialEq)]
struct Sheet {
    page: usize,
    width: f32,
    top: f32,
    height: f32,
    start: f32,
    end: f32,
}

#[derive(Clone, Copy)]
struct Anchor {
    id: usize,
    y: f32,
}

impl Sheet {
    fn anchor(&self, id: usize, rect: TextRect, compact: bool) -> Option<Anchor> {
        let y = self.top + rect.y * self.height;
        let bottom = y + rect.height * self.height;
        // The narrow counter represents the entire visible sheet.
        (compact || (y < self.end && bottom > self.start)).then_some(Anchor { id, y })
    }

    fn pack(
        &self,
        mut anchors: Vec<Anchor>,
        compact: bool,
        selected: Option<usize>,
    ) -> Vec<MarginCard> {
        let available = self.end - self.start;
        if anchors.is_empty() || available < BADGE {
            return vec![];
        }
        anchors.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.id.cmp(&b.id)));
        let capacity = ((available + GAP) / (CARD + GAP)) as usize;
        let shown = if compact {
            0
        } else if anchors.len() > capacity {
            ((available - BADGE) / (CARD + GAP)) as usize
        } else {
            anchors.len()
        };
        let hidden = anchors.len() - shown;
        // Keep the selected entry visible even when the list selected a crowded annotation.
        if shown > 0
            && let Some(i) = anchors.iter().position(|a| Some(a.id) == selected)
            && i >= shown
        {
            anchors.swap(shown - 1, i);
        }
        let mut next = self.start;
        let mut result = Vec::new();
        for (i, a) in anchors
            .iter()
            .take(shown + usize::from(hidden > 0))
            .enumerate()
        {
            let counter = i == shown;
            let size = if counter { BADGE } else { CARD };
            let top = next.max(a.y - size / 2.);
            next = top + size + GAP;
            result.push(MarginCard {
                page: self.page as i32,
                source: a.id as i32,
                sheet_width: self.width,
                top,
                size,
                compact,
                selected: if counter {
                    anchors[shown..].iter().any(|a| Some(a.id) == selected)
                } else {
                    Some(a.id) == selected
                },
                count: if counter { hidden as i32 } else { 0 },
                ..Default::default()
            });
        }
        // Backfill upwards when a cluster reaches the bottom of the visible image.
        let mut end = self.end;
        for card in result.iter_mut().rev() {
            card.top = card.top.min(end - card.size);
            end = card.top - GAP;
        }
        result
    }
}

fn preview(text: &str) -> slint::SharedString {
    text.chars()
        .take(240)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .into()
}

fn pdf_cards(layout: &Layout, sheet: &Sheet, state: &inspector::State) -> Vec<MarginCard> {
    let records = &state.scan.records;
    let anchors = state
        .review
        .visible
        .iter()
        .filter_map(|&id| {
            let r = &records[id];
            if r.page != sheet.page {
                return None;
            }
            sheet.anchor(id, r.rect?, layout.compact)
        })
        .collect();
    let mut cards = sheet.pack(anchors, layout.compact, layout.selected);
    for card in &mut cards {
        let id = card.source as usize;
        let record = &records[id];
        card.source = record.source_index as i32;
        if card.count > 0 {
            continue;
        }
        card.author = review_authors::display_name(&record.author).into();
        card.shade = reviewer_color(&record.author);
        card.preview = if record.contents.trim().is_empty() {
            record.kind.into()
        } else {
            preview(&record.contents)
        };
        let mut thread = String::new();
        if state.reply_parent(id).is_some() {
            thread.push_str(" · Ответ");
        }
        let replies = state.scan.replies.children(id).len();
        if replies > 0 {
            thread.push_str(&format!(" · Ответов {replies}"));
        }
        card.thread = thread.into();
    }
    cards
}

fn local_cards(layout: &Layout, sheet: &Sheet, notes: &ModelRc<DjNote>) -> Vec<MarginCard> {
    let anchors = notes
        .iter()
        .enumerate()
        .filter_map(|(id, note)| {
            if note.page != sheet.page as i32 {
                return None;
            }
            let r = note.boxes.row_data(0)?;
            sheet.anchor(
                id,
                TextRect::clipped(r.x, r.y, r.width, r.height)?,
                layout.compact,
            )
        })
        .collect();
    let mut cards = sheet.pack(anchors, layout.compact, layout.selected);
    for card in &mut cards {
        if card.count == 0
            && let Some(note) = notes.row_data(card.source as usize)
        {
            card.author = note.author;
            card.shade = note.shade;
            card.preview = preview(&note.body);
        }
    }
    cards
}

pub fn sync(ui: &AppWindow, s: &mut DocumentSession) {
    let state = &s.inspector;
    let local = (s.format == Some(DocumentFormat::Djvu)).then(|| ui.get_dj_notes());
    let selected = if local.is_some() {
        usize::try_from(ui.get_dj_selected()).ok()
    } else {
        state.visible_selection()
    };
    let sheets: Vec<_> = s
        .visible
        .clone()
        .filter_map(|page| {
            let p = s.layout.pages.get(page)?;
            let row = s.pages.row_data(page).filter(|r| r.loaded)?;
            let (_, height) = page_layout::image_size(p, &row);
            let top = p.y + (p.height - height) / 2.;
            let start = top.max(s.scroll_top);
            let end = (top + height).min(s.scroll_top + ui.get_viewer_height());
            (end > start).then_some(Sheet {
                page,
                width: p.width,
                height,
                top,
                start,
                end,
            })
        })
        .collect();
    let layout = Layout {
        compact: sheets
            .iter()
            .any(|sheet| sheet.width > ui.get_margin_fit_width()),
        sheets,
        selected,
        local,
        records: state.scan.records.len(),
        filter: state.review.choice_index(),
    };
    if s.margins.last.as_ref() == Some(&layout) {
        return;
    }
    let mut cards = Vec::new();
    for sheet in &layout.sheets {
        cards.extend(match &layout.local {
            Some(notes) => local_cards(&layout, sheet, notes),
            None => pdf_cards(&layout, sheet, state),
        });
    }
    if let Some(record) = state
        .visible_selection()
        .and_then(|id| state.scan.records.get(id))
        && let Some(rect) = record.rect
    {
        ui.set_margin_focus(SelectionRect {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        });
        ui.set_margin_focus_page(record.page as i32);
    } else {
        ui.set_margin_focus_page(-1);
    }
    ui.set_margin_cards(ModelRc::new(VecModel::from(cards)));
    s.margins.last = Some(layout);
}

fn pick(ui: &AppWindow, s: &mut DocumentSession, page: usize, source: usize, list: bool) {
    if !ui.get_margins_visible()
        || !s.margins.enabled
        || !s.visible.contains(&page)
        || s.margins.last.as_ref().is_none_or(|layout| {
            layout
                .local
                .as_ref()
                .is_some_and(|notes| notes != &ui.get_dj_notes())
        })
    {
        return;
    }
    match s.format {
        Some(DocumentFormat::Djvu) if s.context.select_local(ui, page, source) => {}
        Some(DocumentFormat::Pdf) => {
            let state = &mut s.inspector;
            let records = &state.scan.records;
            let Ok(id) =
                records.binary_search_by_key(&(page, source), |r| (r.page, r.source_index))
            else {
                return;
            };
            if !state.review.includes(records, id) || records[id].rect.is_none() {
                return;
            }
            state.select(id);
            ui.set_detail_scroll_y(0.);
        }
        _ => return,
    }
    if list && !(s.inspector.open && s.inspector.comments) {
        crate::set_inspector(ui, s, true, true);
    }
    ui.invoke_focus_document();
}

pub fn install(window: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let st = Rc::clone(tabs);
    let weak = window.as_weak();
    window.on_toggle_margins(move || {
        if let Some(ui) = weak.upgrade()
            && let Some(s) = st.borrow_mut().active_mut()
            && s.count > 0
            && !ui.get_edit_open()
        {
            s.margins.enabled = !s.margins.enabled;
            s.margins.invalidate();
            ui.set_margins_open(s.margins.enabled);
            ui.set_margin_cards(ModelRc::default());
            ui.set_margin_focus_page(-1);
        }
    });
    let st = Rc::clone(tabs);
    let weak = window.as_weak();
    window.on_pick_margin(move |page, source, list| {
        if let Some(ui) = weak.upgrade()
            && let Some(s) = st.borrow_mut().active_mut()
            && let (Ok(page), Ok(source)) = (usize::try_from(page), usize::try_from(source))
        {
            pick(&ui, s, page, source, list);
        }
    });
}
