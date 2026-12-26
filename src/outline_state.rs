//! Owned per-tab outline metadata and presentation state; no native handles.
use crate::document_reader::{DocumentOutline, MAX_OUTLINE_DEPTH, MAX_OUTLINE_NODES};
use std::{
    collections::HashSet,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub const ROW_HEIGHT: f32 = 40.0;
pub const MAX_VISIBLE: usize = 128;

pub struct State {
    pub showing: bool,
    pub scroll_top: f32,
    pub restore_scroll: bool,
    pub dirty: bool,
    pub displayed: Range<usize>,
    pub data: DocumentOutline,
    pub visible: Vec<usize>,
    pub depth: Vec<usize>,
    pub has_children: Vec<bool>,
    pub expanded: HashSet<usize>,
    pub selected: Option<usize>,
    loaded: bool,
    /// The shown outline was built from OCR text, not read from the file.
    synthesized: bool,
    error: Option<String>,
    notice: Option<String>,
    revision: u64,
    pending: Option<Arc<AtomicBool>>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            showing: false,
            scroll_top: 0.0,
            restore_scroll: true,
            dirty: true,
            displayed: 0..0,
            data: DocumentOutline::default(),
            visible: Vec::new(),
            depth: Vec::new(),
            has_children: Vec::new(),
            expanded: HashSet::new(),
            selected: None,
            loaded: false,
            synthesized: false,
            error: None,
            notice: None,
            revision: 0,
            pending: None,
        }
    }
}

impl State {
    pub fn request(&mut self) -> Option<(u64, Arc<AtomicBool>)> {
        if self.loaded || self.pending.is_some() {
            return None;
        }
        self.revision = self.revision.wrapping_add(1);
        let token = Arc::new(AtomicBool::new(false));
        self.pending = Some(Arc::clone(&token));
        self.dirty = true;
        Some((self.revision, token))
    }
    pub fn accept(&mut self, revision: u64, result: Result<DocumentOutline, String>) -> bool {
        if revision != self.revision
            || self
                .pending
                .as_ref()
                .is_none_or(|token| token.load(Ordering::Acquire))
        {
            return false;
        }
        self.pending = None;
        self.loaded = true;
        self.dirty = true;
        match result {
            Err(error) => self.error = Some(error),
            Ok(mut data) => {
                if data.nodes.is_empty() && !self.data.nodes.is_empty() {
                    // Keep an outline synthesized from OCR text: a reply with
                    // no native bookmarks must not wipe the better result.
                    return true;
                }
                if data.nodes.len() > MAX_OUTLINE_NODES {
                    data.nodes.truncate(MAX_OUTLINE_NODES);
                    data.limited = true;
                }
                let mut depth = Vec::with_capacity(data.nodes.len());
                let mut children = vec![false; data.nodes.len()];
                for (index, node) in data.nodes.iter().enumerate() {
                    let level = match node.parent {
                        Some(parent) if parent < index => {
                            children[parent] = true;
                            depth[parent] + 1
                        }
                        None => 0,
                        _ => {
                            self.error = Some("Повреждённая структура оглавления".into());
                            return true;
                        }
                    };
                    if level > MAX_OUTLINE_DEPTH {
                        self.error = Some("Слишком глубокое оглавление".into());
                        return true;
                    }
                    depth.push(level);
                }
                self.data = data;
                self.synthesized = false;
                self.notice = None;
                self.depth = depth;
                self.has_children = children;
                self.expanded = self
                    .depth
                    .iter()
                    .enumerate()
                    .filter_map(|(id, depth)| (*depth == 0 && self.has_children[id]).then_some(id))
                    .collect();
                self.rebuild();
            }
        }
        true
    }

    /// Install an outline built outside the worker (from stored OCR text).
    /// The next worker reply may replace it again; the panel stays open.
    pub fn replace_synthesized(&mut self, outline: DocumentOutline) {
        if !self.synthesized && !self.data.nodes.is_empty() {
            return;
        }
        let mut depth = Vec::with_capacity(outline.nodes.len());
        let mut children = vec![false; outline.nodes.len()];
        for (index, node) in outline.nodes.iter().enumerate() {
            let level = match node.parent {
                Some(parent) if parent < index => {
                    children[parent] = true;
                    depth[parent] + 1
                }
                None => 0,
                _ => return,
            };
            if level > MAX_OUTLINE_DEPTH {
                return;
            }
            depth.push(level);
        }
        self.data = outline;
        self.synthesized = true;
        self.dirty = true;
        self.depth = depth;
        self.has_children = children;
        self.expanded = self
            .depth
            .iter()
            .enumerate()
            .filter_map(|(id, depth)| (*depth == 0 && self.has_children[id]).then_some(id))
            .collect();
        self.rebuild();
        self.selected = None;
        self.notice = (!self.data.nodes.is_empty())
            .then(|| "Оглавление построено из распознанного текста".into());
    }
    fn rebuild(&mut self) {
        self.visible.clear();
        let mut hidden = None;
        for id in 0..self.data.nodes.len() {
            if hidden.is_some_and(|depth| self.depth[id] > depth) {
                continue;
            }
            hidden = None;
            self.visible.push(id);
            if self.has_children[id] && !self.expanded.contains(&id) {
                hidden = Some(self.depth[id]);
            }
        }
        self.dirty = true;
    }
    pub fn toggle(&mut self, id: usize) {
        if !self.has_children.get(id).copied().unwrap_or(false) {
            return;
        }
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        self.notice = None;
        self.rebuild();
    }
    pub fn activate(&mut self, id: usize) -> Option<usize> {
        let node = self.data.nodes.get(id)?;
        let page = node.page;
        self.selected = Some(id);
        self.notice = None;
        if page.is_none() {
            if self.has_children[id] {
                self.toggle(id);
            } else {
                self.notice = Some("Для этой закладки нет перехода внутри файла".into());
            }
        }
        self.dirty = true;
        page
    }
    pub fn status(&self) -> String {
        if self.pending.is_some() {
            "Читаем оглавление…".into()
        } else if self.error.is_some() {
            "Не удалось прочитать оглавление".into()
        } else if let Some(notice) = &self.notice {
            notice.clone()
        } else if self.loaded && self.data.nodes.is_empty() {
            "Закладки и разделы не найдены".into()
        } else if self.data.limited {
            format!(
                "Показана часть оглавления · разделов: {}",
                self.data.nodes.len()
            )
        } else {
            format!("Разделов: {}", self.data.nodes.len())
        }
    }
    pub fn range(&self, top: f32, height: f32) -> Range<usize> {
        if self.visible.is_empty() || !height.is_finite() || height <= 0.0 || !top.is_finite() {
            return 0..0;
        }
        let first = ((top.max(0.0) / ROW_HEIGHT).floor() as usize).min(self.visible.len() - 1);
        let start = first.saturating_sub(1);
        let end = (((top.max(0.0) + height) / ROW_HEIGHT).ceil() as usize)
            .saturating_add(1)
            .min(self.visible.len())
            .min(start.saturating_add(MAX_VISIBLE));
        start..end.max(first + 1)
    }
    pub fn suspend(&mut self) {
        if let Some(token) = self.pending.take() {
            token.store(true, Ordering::Release);
        }
        if self.error.take().is_some() {
            self.loaded = false;
        }
        self.restore_scroll = true;
        self.dirty = true;
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.suspend();
    }
}
