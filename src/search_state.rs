//! Per-tab search state; accepts only the current revision's worker results.
use crate::search::{MAX_HITS, MAX_QUERY_CHARS, SearchHit, SearchUpdate};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct CancelOnDrop(Arc<AtomicBool>);
impl std::ops::Deref for CancelOnDrop {
    type Target = Arc<AtomicBool>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub struct SearchState {
    pub visible: bool,
    pub query: String,
    pub revision: u64,
    pub hits: Vec<SearchHit>,
    pub selected: Option<usize>,
    pub scanned: usize,
    pub total: usize,
    pub text_pages: usize,
    pub errors: usize,
    pub running: bool,
    pub limited: bool,
    pub message: Option<String>,
    pub fatal: Option<String>,
    pub ready_at: Option<Instant>,
    pub cancelled: CancelOnDrop,
}

impl SearchState {
    pub fn edit(&mut self, query: String, total: usize) {
        self.cancelled.store(true, Ordering::Release);
        let revision = self.revision.wrapping_add(1);
        let visible = self.visible;
        *self = Self {
            visible,
            query,
            revision,
            total,
            ..Self::default()
        };
        if self.query.chars().count() > MAX_QUERY_CHARS {
            self.fatal = Some(format!(
                "Запрос не должен превышать {MAX_QUERY_CHARS} символов"
            ));
        } else if !self.query.is_empty() {
            self.running = true;
            self.ready_at = Some(Instant::now() + Duration::from_millis(180));
        }
    }

    pub fn apply(&mut self, update: SearchUpdate) -> bool {
        if update.revision != self.revision
            || self.cancelled.load(Ordering::Acquire)
            || !self.running
        {
            return false;
        }
        self.scanned = update.scanned;
        self.total = update.total;
        self.text_pages = update.text_pages;
        self.errors = update.errors;
        self.running = !update.done;
        self.limited = update.limited;
        self.message = update.last_error;
        self.hits
            .extend(update.hits.into_iter().take(MAX_HITS - self.hits.len()));
        if self.selected.is_none() && !self.hits.is_empty() {
            self.selected = Some(0);
            return true;
        }
        false
    }

    pub fn navigate(&mut self, backwards: bool) -> Option<usize> {
        let len = self.hits.len();
        if len == 0 {
            return None;
        }
        let next = match self.selected {
            Some(i) if backwards => i.checked_sub(1).unwrap_or(len - 1),
            Some(i) => (i + 1) % len,
            None => 0,
        };
        self.selected = Some(next);
        Some(self.hits[next].page)
    }

    pub fn status(&self) -> String {
        if self.query.is_empty() {
            return "Введите текст для поиска".into();
        }
        if let Some(message) = &self.fatal {
            return message.clone();
        }
        if self.running {
            return format!(
                "Проверено {} из {} стр.{}",
                self.scanned,
                self.total,
                if self.errors > 0 {
                    format!(" · ошибок: {}", self.errors)
                } else {
                    String::new()
                }
            );
        }
        if self.limited {
            return format!("Первые {MAX_HITS} совпадений · уточните запрос");
        }
        if self.errors > 0 {
            return format!("Поиск неполный · не прочитано страниц: {}", self.errors);
        }
        if self.text_pages == 0 {
            return "Текстовый слой отсутствует; OCR пока недоступен".into();
        }
        if self.hits.is_empty() {
            "Совпадений нет".into()
        } else {
            format!("Проверено {} стр.", self.scanned)
        }
    }
}
