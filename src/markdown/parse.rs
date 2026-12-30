//! Only owned strings and value types leave the worker. Slint's Rc-backed
//! models are built and dropped on the thread that owns them.
use super::*;
use slint::{SharedString, StyledText};
use std::sync::{Arc, OnceLock, Weak, mpsc};

// Keep all fields explicit so adding one to either Slint struct is a compile
// error until the wire representation has been updated too.
macro_rules! transfer {
    ($wire:ident, $model:ident, {$($field:ident:$ty:ty),* $(,)?}, {$($list:ident:$elem:ty => $plain:ty),* $(,)?}) => {
        struct $wire { $($field:$ty,)* $($list:Vec<$plain>,)* }
        impl From<$model> for $wire {
            fn from(v:$model)->Self {
                Self { $($field:v.$field,)* $($list:v.$list.iter().map(Into::into).collect(),)* }
            }
        }
        impl From<$wire> for $model {
            fn from(v:$wire)->Self {
                Self { $($field:v.$field,)* $($list: if v.$list.is_empty() {
                    Default::default()
                } else {
                    ModelRc::new(VecModel::from(v.$list.into_iter().map(<$elem>::from).collect::<Vec<_>>()))
                },)* }
            }
        }
    }
}

transfer!(Cell, NoteCell, {
    link_source: SharedString, display_bytes: i32, formula: SharedString, formula_offset: i32,
    raw: SharedString, value: SharedString, styled: StyledText, styled_dark: StyledText,
    rich: bool, align: i32, start: i32, bytes: i32, prefix: SharedString
}, { marks: crate::NoteMark => crate::NoteMark, photos: crate::NotePhoto => crate::NotePhoto });

transfer!(Row, NoteBlock, {
    list_item: bool, task_state: i32, task_prefix: SharedString, task_slot: SharedString,
    task_offset: i32, task_number: SharedString, code_head: bool, code_tail: bool,
    language: SharedString, lex_state: i32, meta: i32, meta_key: SharedString, meta_value: SharedString,
    science: SharedString, body: SharedString, covered: bool, math_first: i32, math_last: i32,
    raw: SharedString, value: SharedString, rich: bool, level: i32, code: bool, muted: bool,
    table: bool, header: bool, divider: bool, fence: bool, rule: bool, quotes: i32, callout: i32,
    tone: i32, outer: i32, head: bool, fold: i32, hidden: bool, section_end: i32, section_folded: bool
}, { meta_tags: SharedString => SharedString, cells: NoteCell => Cell });

struct Job {
    generation: u64,
    text: SharedString,
    opening: bool,
    reply: mpsc::Sender<Option<Parsed>>,
}

struct Parsed {
    generation: u64,
    starts: Vec<usize>,
    rows: std::vec::IntoIter<Row>,
    words: Option<i32>,
}

impl Job {
    fn run(&self, active: &Weak<Self>) -> Option<Parsed> {
        let (starts, blocks) = render::structure(&self.text);
        let mut rows = Vec::with_capacity(blocks.len());
        let mut words = self.opening.then_some(0);
        for mut block in blocks {
            if active.strong_count() == 1 {
                return None;
            }
            if !block.table {
                render::refresh(&mut block);
            }
            if let Some(total) = &mut words {
                *total += word_count(&block);
            }
            rows.push(Row::from(block));
        }
        Some(Parsed {
            generation: self.generation,
            starts,
            rows: rows.into_iter(),
            words,
        })
    }
}

// One worker for all tabs. Queued jobs only hold weak references: closing
// a tab or typing again immediately releases its queued source and reply.
fn worker() -> Option<&'static mpsc::Sender<Weak<Job>>> {
    static WORKER: OnceLock<Option<mpsc::Sender<Weak<Job>>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Weak<Job>>();
            std::thread::Builder::new()
                .name("markdown-parse".into())
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    for active in rx {
                        let Some(job) = active.upgrade() else {
                            continue;
                        };
                        let result =
                            std::panic::catch_unwind(|| job.run(&active)).unwrap_or_default();
                        let _ = job.reply.send(result);
                    }
                })
                .ok()?;
            Some(tx)
        })
        .as_ref()
}

// Do not change the live folds, row offsets or caret while diffing. An
// intervening edit discards the whole revision, including these staged flags.
struct Changes {
    remaining: std::iter::Enumerate<std::vec::IntoIter<NoteBlock>>,
    dirty: Vec<(usize, NoteBlock)>,
    sections: sections::Sections,
    folded: i32,
    has_sections: bool,
}

struct Pending {
    job: Arc<Job>,
    reply: mpsc::Receiver<Option<Parsed>>,
    parsed: Option<Parsed>,
    ready: Vec<NoteBlock>,
    changes: Option<Changes>,
}

#[derive(Default)]
pub(super) struct Pipeline {
    generation: u64,
    pending: Option<Pending>,
}

impl Pipeline {
    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
    }

    fn start(&mut self, text: SharedString, opening: bool) -> Option<()> {
        let (reply, rx) = mpsc::channel();
        let job = Arc::new(Job {
            generation: self.generation,
            text,
            opening,
            reply,
        });
        worker()?.send(Arc::downgrade(&job)).ok()?;
        self.pending = Some(Pending {
            job,
            reply: rx,
            parsed: None,
            ready: Vec::new(),
            changes: None,
        });
        Some(())
    }
}

const LOADING: &str = "Открываем заметку…";

impl State {
    pub(super) fn open_note(id: u64, file: Note, text: String) -> Self {
        if text.len() < 64 * 1024 {
            return Self::new(id, file, text);
        }
        let mut note = Self::new(id, file, String::new());
        note.text = text.into();
        note.clean = note.text.clone();
        note.view.initial = note.text.clone();
        note.view.status = LOADING.into();
        note.render_at = Some(Instant::now());
        note.advance_preview();
        note
    }

    pub(super) fn clear_loading(&mut self) {
        if self.view.status == LOADING {
            self.view.status = Default::default();
        }
    }

    // Only the owner thread attaches Slint models. Time-slice that conversion
    // and publish a complete revision so no action sees a partly rebuilt table.
    pub(super) fn advance_preview(&mut self) -> bool {
        if self.render_at.is_none_or(|at| at > Instant::now()) {
            return false;
        }
        let Some(pending) = &mut self.parse.pending else {
            if self
                .parse
                .start(self.text.clone(), self.view.status == LOADING)
                .is_none()
            {
                self.render();
                return true;
            }
            return false;
        };
        if pending.parsed.is_none() {
            match pending.reply.try_recv() {
                Ok(Some(parsed))
                    if parsed.generation == self.parse.generation
                        && pending.job.generation == self.parse.generation =>
                {
                    pending.ready.reserve_exact(parsed.rows.len());
                    pending.parsed = Some(parsed);
                }
                Err(mpsc::TryRecvError::Empty) => return false,
                _ => {
                    self.parse.cancel();
                    self.render_at = None;
                    self.view.status =
                        "Не удалось обновить просмотр. Текст доступен в исходнике.".into();
                    return true;
                }
            }
        }
        let parsed = pending.parsed.as_mut().unwrap();
        let start = Instant::now();
        while parsed.rows.len() > 0 {
            pending
                .ready
                .extend(parsed.rows.by_ref().take(128).map(NoteBlock::from));
            if start.elapsed() >= Duration::from_millis(3) {
                return false;
            }
        }
        if parsed.words.is_none() {
            let changes = pending.changes.get_or_insert_with(|| {
                let mut fresh = std::mem::take(&mut pending.ready);
                let mut sections = self.sections.clone();
                let mut view = self.view.clone();
                sections.rebase(&view, &fresh);
                callout::apply(&mut fresh, &self.folds);
                sections.apply(&mut fresh, &mut view);
                Changes {
                    remaining: fresh.into_iter().enumerate(),
                    dirty: Vec::new(),
                    sections,
                    folded: view.folded_sections,
                    has_sections: view.has_sections,
                }
            });
            while changes.remaining.len() > 0 {
                for (i, b) in changes.remaining.by_ref().take(128) {
                    if self
                        .view
                        .blocks
                        .row_data(i)
                        .is_none_or(|old| Self::row_changed(&old, &b))
                    {
                        changes.dirty.push((i, b));
                    }
                }
                if start.elapsed() >= Duration::from_millis(3) {
                    return false;
                }
            }
        }
        let pending = self.parse.pending.take().unwrap();
        let parsed = pending.parsed.unwrap();
        self.render_at = None;
        self.clear_loading();
        self.starts = parsed.starts;
        if let Some(changes) = pending.changes {
            self.sections = changes.sections;
            self.view.folded_sections = changes.folded;
            self.view.has_sections = changes.has_sections;
            self.publish_rows(self.starts.len(), changes.dirty.into_iter(), true);
        } else {
            let mut rows = pending.ready;
            callout::apply(&mut rows, &self.folds);
            self.sections.apply(&mut rows, &mut self.view);
            self.view.words = parsed.words.unwrap();
            self.view.blocks = ModelRc::new(VecModel::from(rows));
            self.refresh_plan();
        }
        true
    }
}
