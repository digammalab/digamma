//! Nonblocking, per-tab editor. The ordered VIEW event alone advances content.
use crate::{
    document_reader::{PageSize, TextRect},
    document_version::{Advanced, Key, ViewGuard},
    document_worker::WorkerRequest,
    edit_availability::{self, Grade, Issue, Recovery, Scope},
    win_path::display_path,
    worker_documents::{EditCommand, EditResult, SaveMode},
};
use paperflow_edit::formatting::{FontChoice, FontToken, Style};
use paperflow_edit::session::{Candidate, Direction, Entry, HistoryInfo, ObjectToken};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

pub const COLOR_PRESETS: [[u8; 3]; 7] = [
    [0, 0, 0],
    [220, 38, 38],
    [217, 119, 6],
    [22, 128, 61],
    [37, 99, 235],
    [124, 58, 237],
    [255, 255, 255],
];
pub fn hex_color(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}
pub fn parse_color(value: &str) -> Option<[u8; 3]> {
    let value = value.trim().strip_prefix('#').unwrap_or(value.trim());
    if value.len() != 6 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some([
        u8::from_str_radix(&value[0..2], 16).ok()?,
        u8::from_str_radix(&value[2..4], 16).ok()?,
        u8::from_str_radix(&value[4..6], 16).ok()?,
    ])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Begin,
    Catalog,
    Background,
    Assess,
    Prepare,
    Preview,
    Commit,
    History,
    Save(SaveMode),
    Summary,
}
struct Pending {
    key: Key,
    operation: Operation,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Receiver<paperflow_edit::Result<EditResult>>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub enum AfterEdit {
    Select(u32, PageSize, (f32, f32)),
    Save(SaveMode, std::path::PathBuf),
    Read,
}

#[derive(Default)]
pub struct State {
    masks: Vec<paperflow_edit::paragraph::Mask>,
    pub background: Option<Image>,
    proof_request: Option<Pending>,
    pub proof: Option<Image>,
    pub proof_layout: Option<paperflow_edit::paragraph::ProofLayout>,
    pub conflict: Option<paperflow_edit::paragraph::Conflict>,
    pub caret_point: Option<(f32, f32)>,
    after_edit: Option<AfterEdit>,
    live_due: Option<std::time::Instant>,
    finish_text: bool,
    pub queued_text: Option<String>,
    /// Only explicit text editing changes the reader's tools and pointer handling.
    pub mode: bool,
    annotating: bool,
    /// 0 = exact object, 1 = reflow, 2 = explicit visual correction.
    pub tool: i32,
    pub block_width: Option<f32>,
    pub manual: Option<[f32; 4]>,
    pub drag_start: Option<(f32, f32)>,
    pub ocr: Option<Arc<crate::document_reader::PageTextLayout>>,
    block_fonts: Vec<FontChoice>,
    pub dirty: bool,
    pub notice: String,
    pub selected: Option<Entry>,
    pub replacement: String,
    pub candidate: Option<Candidate>,
    pub image: Option<Image>,
    pub removing_annotation: bool,
    pub reply_preview: Option<(usize, String)>,
    pub annotation_offset: Option<[f32; 2]>,
    pub page: u32,
    pub size: Option<PageSize>,
    pub issue: Option<Issue>,
    issue_detail: Option<(String, String)>,
    pub history: HistoryInfo,
    pub fonts: Vec<FontChoice>,
    pub format_font: Option<FontToken>,
    pub format_size: Option<String>,
    pub format_color: Option<String>,
    pub format_x: Option<String>,
    pub format_y: Option<String>,
    pub saved_copy: Option<std::path::PathBuf>,
    save_failure: Option<String>,
    advancing_history: Option<Direction>,
    grade: Grade,
    scope: Scope,
    qualified: Option<ObjectToken>,
    denied_page: Option<(Key, u32, Issue)>,
    denied_object: Option<(ObjectToken, Issue)>,
    bound: bool,
    blocked: bool,
    catalog: Vec<Entry>,
    catalog_page: Option<u32>,
    scan_ocr: bool,
    pick: Option<(f32, f32)>,
    pending: Option<Pending>,
    commit_ack: Option<Advanced>,
}

impl State {
    pub fn switch_tool(
        &mut self,
        tool: i32,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if self.busy() || self.changed_draft() || !(0..=2).contains(&tool) {
            return;
        }
        self.cancel(false, guard, tx);
        self.catalog_page = None;
        self.scan_ocr = false;
        self.catalog.clear();
        self.denied_page = None;
        self.denied_object = None;
        self.block_fonts.clear();
        self.masks.clear();
        self.manual = None;
        self.ocr = None;
        self.tool = tool;
        if !self.blocked {
            self.issue = None;
        }
        self.notice = self.hint().into();
    }
    fn hint(&self) -> &'static str {
        match self.tool {
            1 => "Щёлкните по тексту на странице",
            2 => "Щёлкните по тексту или обведите участок скана",
            _ => "Нажмите на отдельный текстовый объект.",
        }
    }
    fn input_ok(&self) -> bool {
        if self.tool == 0 {
            paperflow_edit::supported_text(&self.replacement)
        } else {
            paperflow_edit::paragraph::valid(&self.replacement)
        }
    }
    pub fn drag_block(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if self.tool == 0
            || !self.can_edit_text()
            || self.busy()
            || ![x, y, width].iter().all(|n| n.is_finite())
        {
            return;
        }
        let [dx, dy] = self.offset().unwrap_or_default();
        self.discard(guard, tx);
        if width != 0. {
            let o = &self.selected.as_ref().unwrap().object;
            let old = self
                .block_width
                .unwrap_or((o.bounds[2] - o.bounds[0] + o.size * 0.3).max(o.size * 5.));
            self.block_width = Some((old + width).clamp(12., 10000.));
        } else {
            self.format_x = Some(format!("{:.2}", dx + x));
            self.format_y = Some(format!("{:.2}", -dy + y));
        }
        self.validate_draft();
    }
    pub fn assessment(&self) -> String {
        if self.mode && self.tool != 0 && self.issue.is_none() && self.selected.is_some() {
            return if self.tool == 2 {
                "Корректор · белая заливка поверх оригинала. Исходный текст остаётся в файле."
                    .into()
            } else {
                format!(
                    "Абзац · стр. {} · Enter — новая строка · Ctrl+Enter — применить",
                    self.page
                )
            };
        }
        if self.issue.is_none() && self.reply_preview.is_some() && self.grade == Grade::CandidateA {
            return format!("Ответ на стр. {} · сохраняем", self.page);
        }
        if self.issue.is_none() && self.grade == Grade::AppliedA {
            return format!("Страница {} · изменение применено", self.page);
        }
        self.issue
            .as_ref()
            .map(|i| i.label(self.page))
            .unwrap_or_else(|| edit_availability::label(self.scope, self.grade, self.page))
    }
    pub fn mode_available(&self) -> bool {
        !self.blocked
    }
    pub fn pdf_bound(&self) -> bool {
        self.bound
    }
    // Busy is a separate UI constraint. This capability changes only when the
    // exact selected token has passed a read-only audit, never just on a click.
    pub fn can_edit_text(&self) -> bool {
        self.mode
            && self.bound
            && !self.blocked
            && self.qualified.is_some()
            && self
                .selected
                .as_ref()
                .is_some_and(|s| Some(s.token) == self.qualified)
    }
    /// Text for a bug report: versions, codes and the page number. It never
    /// contains the file name, its path or anything read from its pages.
    pub fn diagnostics(&self) -> Option<String> {
        let issue = self.issue.as_ref()?;
        let mut report = format!(
            "Digamma {}\nкод: {}\nобласть: {:?}\nстраница: {}",
            env!("CARGO_PKG_VERSION"),
            issue.code,
            issue.scope,
            self.page
        );
        if let Some((code, detail)) = &self.issue_detail
            && *code == issue.code
        {
            report.push_str("\nподробности: ");
            report.extend(detail.chars().take(200));
        }
        Some(report)
    }
    fn fail(&mut self, code: &str, context: Scope) {
        self.conflict = None;
        let issue = Issue::from_code(code, context);
        if !issue.known {
            eprintln!("edit availability: unrecognized refusal {code}");
        }
        self.blocked |= issue.locks_document();
        if issue.recovery != Recovery::Text {
            self.qualified = None;
        }
        self.notice = format!("{}. {} {}", issue.title, issue.message, issue.action);
        if code == "unqualified_request_text"
            && let Some(c) = paperflow_edit::unsupported_symbol(&self.replacement)
        {
            self.notice = format!(
                "Символ «{}» (U+{:04X}). {}",
                c.escape_debug(),
                u32::from(c),
                self.notice
            );
        }
        self.issue = Some(issue);
    }
    fn fail_edit(&mut self, error: &paperflow_edit::Error, context: Scope) {
        self.fail(error.code, context);
        if matches!(
            error.code,
            "replacement_not_encodable"
                | "system_font_missing_glyph"
                | "missing_glyphs"
                | "type1_missing_glyph"
                | "russian_requires_embedded_font"
        ) && let Some(hex) = error.detail.strip_prefix("U+")
            && (4..=6).contains(&hex.len())
            && let Ok(code) = u32::from_str_radix(hex, 16)
            && let Some(symbol) = char::from_u32(code)
            && paperflow_edit::supported_text(&symbol.to_string())
        {
            self.notice = format!("Символ «{symbol}» (U+{code:04X}). {}", self.notice);
        }
        if self.tool == 1
            && let Some(conflict) = error.conflict.as_deref()
        {
            self.conflict = Some(*conflict);
            self.notice = format!(
                "{} · доступно {} пт, нужно {} пт. {}",
                if error.code == "paragraph_bounds" {
                    "Край страницы"
                } else {
                    "Пересечение"
                },
                conflict.available,
                conflict.required,
                if conflict.lift > 0 {
                    "Сверху есть место для сдвига."
                } else if conflict.widen > 0 {
                    "Справа есть место для текста."
                } else {
                    "Расширьте рамку или переместите абзац."
                }
            );
        }
    }

    fn clear_assessment(&mut self) {
        self.qualified = None;
        if self.issue.is_none() {
            self.grade = Grade::Unchecked;
            self.scope = Scope::Document;
        }
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some() || self.commit_ack.is_some()
    }
    pub fn changed_draft(&self) -> bool {
        self.selected.as_ref().is_some_and(|s| {
            self.block_width.is_some()
                || s.object.text != self.replacement
                || self.format_font.is_some()
                || self.color_changed()
                || self.offset().is_none_or(|v| v != [0.0; 2])
                || self
                    .points()
                    .is_none_or(|p| (p - s.object.size).abs() > 0.0001)
        })
    }
    pub fn points(&self) -> Option<f32> {
        match &self.format_size {
            Some(input) => input
                .trim()
                .replace(',', ".")
                .parse::<f32>()
                .ok()
                .filter(|n| n.is_finite() && (1.0..=144.0).contains(n)),
            None => self.selected.as_ref().map(|s| s.object.size),
        }
    }
    pub fn offset(&self) -> Option<[f32; 2]> {
        let parse = |v: &Option<String>| match v {
            None => Some(0.0),
            Some(v) => v
                .trim()
                .replace(',', ".")
                .parse::<f32>()
                .ok()
                .filter(|n| n.is_finite() && n.abs() <= 10000.0),
        };
        // UI coordinates follow the page on screen: positive Y goes down.
        Some([parse(&self.format_x)?, -parse(&self.format_y)?])
    }
    pub fn font_index(&self) -> i32 {
        self.format_font
            .as_ref()
            .and_then(|token| self.fonts.iter().position(|f| &f.token == token))
            .map_or(0, |i| i as i32 + 1)
    }
    pub fn original_rgb(&self) -> Option<[u8; 3]> {
        self.selected
            .as_ref()
            .map(|s| [s.object.fill[0], s.object.fill[1], s.object.fill[2]])
    }
    pub fn rgb(&self) -> Option<[u8; 3]> {
        match &self.format_color {
            Some(input) => parse_color(input),
            None => self.original_rgb(),
        }
    }
    pub fn color_changed(&self) -> bool {
        self.format_color.is_some() && (self.rgb().is_none() || self.rgb() != self.original_rgb())
    }
    pub fn color_index(&self) -> i32 {
        if !self.color_changed() {
            return 0;
        }
        self.rgb()
            .and_then(|rgb| COLOR_PRESETS.iter().position(|p| *p == rgb))
            .map_or(8, |i| i as i32 + 1)
    }
    pub fn source_layout(&self) -> Option<&paperflow_edit::paragraph::Layout> {
        let s = self.selected.as_ref()?;
        self.masks
            .iter()
            .find(|m| m.token() == s.token)
            .map(|m| &m.layout)
    }
    pub fn original_layout(&self) -> Option<&paperflow_edit::paragraph::Layout> {
        if self.tool != 1
            || self.format_font.is_some()
            || self.rgb().is_none()
            || self.points().is_none()
            || self.offset().is_none()
        {
            return None;
        }
        self.source_layout()
    }
    fn reset_format(&mut self) {
        self.proof_request = None;
        self.proof = None;
        self.proof_layout = None;
        self.conflict = None;
        self.reply_preview = None;
        self.block_width = None;
        self.caret_point = None;
        self.background = None;
        self.fonts.clear();
        self.format_font = None;
        self.format_size = None;
        self.format_color = None;
        self.format_x = None;
        self.format_y = None;
    }
    fn assessed(&mut self, token: ObjectToken, key: Key, fonts: Vec<FontChoice>) {
        if self.selected.as_ref().is_some_and(|s| s.token == token)
            && token.key == key
            && token.page == self.page
            && fonts
                .iter()
                .all(|f| f.token.key == key && f.token.page == token.page)
        {
            self.qualified = Some(token);
            self.fonts = fonts;
            self.grade = Grade::OriginalA;
            self.scope = Scope::Object;
            self.notice = "Исходный объект проверен. Изменения отобразятся автоматически.".into();
        } else {
            self.fail("native_selection_not_unique_or_stale", Scope::Object);
        }
    }
    pub fn change_format(
        &mut self,
        font: Option<i32>,
        size: Option<String>,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if self.busy() || !self.can_edit_text() {
            return;
        }
        let token = if let Some(index) = font {
            if index == 0 {
                if self.tool == 1 {
                    self.block_width = None;
                }
                None
            } else {
                let Some(choice) = index
                    .checked_sub(1)
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| self.fonts.get(i))
                else {
                    return;
                };
                Some(choice.token.clone())
            }
        } else {
            self.format_font.clone()
        };
        self.discard(guard, tx);
        self.format_font = token;
        if let Some(size) = size {
            self.format_size = Some(size.chars().take(32).collect());
        }
        self.validate_draft();
    }
    pub fn change_color(
        &mut self,
        input: Option<String>,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if self.busy() || !self.can_edit_text() {
            return;
        }
        self.discard(guard, tx);
        self.format_color = input.map(|s| s.chars().take(32).collect());
        self.validate_draft();
    }
    pub fn change_position(
        &mut self,
        axis: i32,
        input: String,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if self.busy() || !self.can_edit_text() || !matches!(axis, 0 | 1) {
            return;
        }
        self.discard(guard, tx);
        let value = Some(input.chars().take(32).collect());
        if axis == 0 {
            self.format_x = value;
        } else {
            self.format_y = value;
        }
        self.validate_draft();
    }
    pub fn can_finish_block(&self) -> bool {
        self.tool != 0 && self.selected.is_some() && self.changed_draft() && self.can_prepare()
    }
    pub fn finish_then(&mut self, key: Key, action: AfterEdit, tx: &mpsc::Sender<WorkerRequest>) {
        if self.can_finish_block() {
            self.after_edit = Some(action);
            self.finish_text(key, tx);
        }
    }
    pub fn finish_text(&mut self, key: Key, tx: &mpsc::Sender<WorkerRequest>) {
        if self.can_preview_text() {
            self.finish_text = true;
            if self.can_prepare() {
                self.prepare(key, tx);
            }
        }
    }
    pub fn can_preview_text(&self) -> bool {
        self.can_prepare() || (self.selected.is_some() && self.rendering_draft())
    }
    pub fn rendering_draft(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| matches!(p.operation, Operation::Prepare | Operation::Preview))
    }
    pub fn live_tick(&mut self, key: Key, guard: &mut ViewGuard, tx: &mpsc::Sender<WorkerRequest>) {
        if self.busy() {
            return;
        }
        // The ordered view event clears the old selection. Only after the
        // new revision is bound and acknowledged may a follow-up use it.
        if self.selected.is_none()
            && self.can_save()
            && let Some(next) = self.after_edit.take()
        {
            match next {
                AfterEdit::Select(page, size, point) => {
                    self.choose(key, page, size, point, guard, tx)
                }
                AfterEdit::Read => self.cancel(true, guard, tx),
                AfterEdit::Save(mode, path) => self.save(key, mode, path, tx),
            }
            return;
        }
        if let Some(value) = self.queued_text.take() {
            let finish = self.finish_text;
            self.change_text(value, guard, tx);
            self.finish_text = finish;
        }
        if self.can_commit() && (self.selected.is_none() || self.finish_text) {
            self.finish_text = false;
            self.commit(key, tx);
        } else if self.can_prepare()
            && self.issue.is_none()
            && self
                .live_due
                .is_some_and(|t| std::time::Instant::now() >= t)
        {
            self.live_due = None;
            if self.tool == 1 {
                self.request_proof(key, tx);
            } else {
                self.prepare(key, tx);
            }
        }
        if self.issue.is_some() {
            self.finish_text = false;
        }
    }
    fn validate_draft(&mut self) {
        self.live_due = Some(std::time::Instant::now() + std::time::Duration::from_millis(260));
        self.issue = None;
        self.grade = Grade::OriginalA;
        self.scope = Scope::Object;
        if self.tool != 0 && self.original_layout().is_none() {
            self.live_due = None;
        }
        if !self.input_ok() {
            if self.tool != 0 {
                self.fail("paragraph_text_limit", Scope::Replacement);
                return;
            }
            self.fail("unqualified_request_text", Scope::Replacement);
        } else if self.points().is_none() {
            self.fail("format_invalid_size", Scope::Replacement);
        } else if self.rgb().is_none() {
            self.fail("format_invalid_color", Scope::Replacement);
        } else if self.offset().is_none() {
            self.fail("format_invalid_position", Scope::Replacement);
        } else {
            if self.tool != 0 {
                if self.tool == 1
                    && self.format_font.is_none()
                    && (self.block_width.is_some() || self.replacement.contains('\n'))
                {
                    self.notice =
                        "Переносим строки с исходными шрифтами. Ctrl+Enter — применить.".into();
                    return;
                }
                self.notice =
                    "Ctrl+Enter или щелчок вне абзаца — применить. Esc — отменить.".into();
                return;
            }
            self.notice="Изменения появятся на странице автоматически. Enter или «Готово» завершает правку.".into();
        }
    }
    pub fn at_risk(&self) -> bool {
        self.dirty
            || self.candidate.is_some()
            || self.changed_draft()
            || self.pending.as_ref().is_some_and(|p| {
                matches!(
                    p.operation,
                    Operation::Prepare
                        | Operation::Commit
                        | Operation::History
                        | Operation::Save(_)
                )
            })
    }
    pub fn can_prepare(&self) -> bool {
        self.can_edit_text()
            && !self.busy()
            && self.changed_draft()
            && self.input_ok()
            && self.points().is_some()
            && self.rgb().is_some()
            && self.offset().is_some()
            && self.candidate.is_none()
    }
    pub fn can_commit(&self) -> bool {
        (self.mode || self.annotating)
            && !self.blocked
            && !self.busy()
            && self.candidate.is_some()
            && self.image.is_some()
    }
    pub fn can_history(&self, direction: Direction) -> bool {
        self.bound
            && !self.blocked
            && !self.busy()
            && !self.changed_draft()
            && self.candidate.is_none()
            && match direction {
                Direction::Undo => self.history.undo > 0,
                Direction::Redo => self.history.redo > 0,
            }
    }
    pub fn can_save(&self) -> bool {
        self.dirty && self.can_export()
    }
    pub fn can_export(&self) -> bool {
        self.bound && !self.busy() && !self.changed_draft() && self.candidate.is_none()
    }
    pub fn save(
        &mut self,
        key: Key,
        mode: SaveMode,
        path: std::path::PathBuf,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if !self.can_export() || (mode != SaveMode::Detached && !self.dirty) {
            return;
        }
        // Completing a paragraph can defer this action past a change of vault.
        if mode == SaveMode::Library && crate::library::vault_root().as_ref() != Some(&path) {
            self.notice = save_error("save_library_path").into();
            return;
        }
        self.save_failure = None;
        self.notice = if mode == SaveMode::Library {
            "Сохраняем PDF в библиотеке…"
        } else {
            "Записываем и проверяем копию PDF…"
        }
        .into();
        self.send(key, Operation::Save(mode), tx, |cancel| EditCommand::Save {
            key,
            mode,
            path,
            cancel,
        });
    }
    pub fn history(
        &mut self,
        key: Key,
        direction: Direction,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if !self.can_history(direction) {
            return;
        }
        self.cancel(false, guard, tx);
        self.issue = None;
        self.grade = Grade::Unchecked;
        self.scope = Scope::Document;
        self.advancing_history = Some(direction);
        self.notice = match direction {
            Direction::Undo => "Отменяем последнее применённое изменение…",
            Direction::Redo => "Повторяем отменённое изменение…",
        }
        .into();
        self.send(key, Operation::History, tx, |cancel| EditCommand::History {
            key,
            direction,
            cancel,
        });
        if self.pending.is_none() {
            self.advancing_history = None;
        }
    }
    fn send(
        &mut self,
        key: Key,
        operation: Operation,
        tx: &mpsc::Sender<WorkerRequest>,
        command: impl FnOnce(Arc<AtomicBool>) -> EditCommand,
    ) {
        debug_assert!(self.pending.is_none());
        let cancel = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::channel();
        if tx
            .send(WorkerRequest::Edit {
                command: command(Arc::clone(&cancel)),
                reply,
            })
            .is_err()
        {
            self.fail("worker_disconnected", Scope::Document);
            return;
        }
        self.pending = Some(Pending {
            key,
            operation,
            cancel,
            reply: receiver,
        });
    }
    pub fn enable(&mut self, key: Key, tx: &mpsc::Sender<WorkerRequest>) {
        if self.busy() || self.blocked {
            return;
        }
        self.mode = true;
        self.bind_pdf(key, tx);
    }

    pub fn begin_annotation(
        &mut self,
        key: Key,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if self.busy() || self.blocked || self.changed_draft() || self.candidate.is_some() {
            return;
        }
        self.cancel(false, guard, tx);
        self.issue = None;
        self.bind_pdf(key, tx);
    }

    fn bind_pdf(&mut self, key: Key, tx: &mpsc::Sender<WorkerRequest>) {
        if self.bound {
            if self.issue.is_none() {
                self.notice = if self.mode {
                    self.hint().into()
                } else {
                    String::new()
                };
            }
        } else {
            self.issue = None;
            self.grade = Grade::Checking;
            self.scope = Scope::Document;
            self.notice = "Проверяем доступность правки…".into();
            self.send(key, Operation::Begin, tx, |cancel| EditCommand::Begin {
                key,
                cancel,
            });
        }
    }
    pub fn discard(&mut self, guard: &mut ViewGuard, tx: &mpsc::Sender<WorkerRequest>) {
        self.after_edit = None;
        self.proof_request = None;
        self.proof = None;
        self.proof_layout = None;
        self.conflict = None;
        self.live_due = None;
        self.queued_text = None;
        self.finish_text = false;
        self.annotating = false;
        self.removing_annotation = false;
        self.reply_preview = None;
        self.annotation_offset = None;
        self.image = None;
        guard.discard_preview();
        if let Some(candidate) = self.candidate.take() {
            // FIFO before a new prepare; an old candidate can never discard a newer one.
            let (reply, _) = mpsc::channel();
            let _ = tx.send(WorkerRequest::Edit {
                command: EditCommand::Discard { candidate },
                reply,
            });
        }
    }
    pub fn cancel(
        &mut self,
        leave_mode: bool,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if let Some(request) = &self.pending {
            request.cancel.store(true, Ordering::Release);
        }
        self.discard(guard, tx);
        self.selected = None;
        self.reset_format();
        self.clear_assessment();
        self.replacement.clear();
        self.pick = None;
        self.manual = None;
        self.drag_start = None;
        if leave_mode {
            self.mode = false;
        }
        if self.issue.is_some() {
            return;
        }
        self.notice = if self.busy() {
            "Отменяем операцию…"
        } else if leave_mode {
            "Режим просмотра. Подтверждённые изменения сессии сохранены."
        } else {
            "Черновик отменён. Подтверждённые изменения сессии сохранены."
        }
        .into();
    }
    pub fn change_text(
        &mut self,
        text: String,
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if self.rendering_draft() && self.can_edit_text() {
            self.queued_text = Some(text);
            self.finish_text = false;
            return;
        }
        if self.busy() || !self.can_edit_text() {
            return;
        }
        self.discard(guard, tx);
        if self.tool != 0 {
            self.replacement = text
                .replace("\r\n", "\n")
                .replace('\r', "\n")
                .replace('\t', "    ");
            self.validate_draft();
            return;
        }
        let mut end = text.len().min(4096);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.replacement = text[..end].into();
        self.validate_draft();
    }
    pub fn choose(
        &mut self,
        key: Key,
        page: u32,
        size: PageSize,
        point: (f32, f32),
        guard: &mut ViewGuard,
        tx: &mpsc::Sender<WorkerRequest>,
    ) {
        if !self.mode || !self.bound || self.busy() || self.blocked {
            return;
        }
        if self.tool != 0 && self.changed_draft() {
            if self.tool == 1 {
                self.finish_then(key, AfterEdit::Select(page, size, point), tx);
            } else {
                self.finish_text(key, tx);
            }
            return;
        }
        self.discard(guard, tx);
        self.selected = None;
        self.reset_format();
        self.qualified = None;
        self.issue = None;
        self.replacement.clear();
        self.size = Some(size);
        self.page = page;
        self.grade = Grade::Unchecked;
        self.scope = Scope::Page;
        if let Some((denied_key, denied_page, issue)) = &self.denied_page
            && *denied_key == key
            && *denied_page == page
        {
            self.fail(&issue.code.clone(), Scope::Page);
            return;
        }
        if self.catalog_page == Some(page) {
            self.select_point(point);
        } else {
            self.catalog.clear();
            self.catalog_page = None;
            self.scan_ocr = false;
            self.pick = Some(point);
            self.notice = "Читаем текстовые объекты страницы…".into();
            let tool = self.tool;
            let ocr = self.ocr.take();
            self.send(key, Operation::Catalog, tx, |cancel| {
                if tool != 0 {
                    EditCommand::Paragraphs {
                        key,
                        page,
                        correction: tool == 2,
                        size,
                        ocr,
                        cancel,
                    }
                } else {
                    EditCommand::EditableCatalog { key, page, cancel }
                }
            });
        }
    }
    fn select_point(&mut self, point: (f32, f32)) {
        self.reset_format();
        if self.tool != 0 {
            let manual = if self.tool == 2 {
                self.manual.take().and_then(|bounds| {
                    let mut entry = paperflow_edit::paragraph::corrections(
                        self.block_fonts.first()?.token.key,
                        self.page,
                        vec![paperflow_edit::paragraph::Fragment {
                            text: "…".into(),
                            bounds,
                        }],
                    )
                    .pop()?;
                    entry.object.size = ((bounds[3] - bounds[1]) * 0.78).clamp(4., 12.);
                    entry.object.text.clear();
                    Some(entry)
                })
            } else {
                None
            };
            let selected = manual.as_ref().or_else(|| {
                self.catalog
                    .iter()
                    .filter(|e| {
                        self.size
                            .and_then(|size| object_rect(&e.object, size))
                            .is_some_and(|r| {
                                point.0 >= r.x - 0.003
                                    && point.0 <= r.x + r.width + 0.003
                                    && point.1 >= r.y - 0.003
                                    && point.1 <= r.y + r.height + 0.003
                            })
                    })
                    .min_by(|a, b| {
                        let area = |e: &Entry| {
                            let [l, b, r, t] = e.object.bounds;
                            (r - l) * (t - b)
                        };
                        area(a).total_cmp(&area(b))
                    })
            });
            let Some(entry) = selected else {
                self.notice = if self.tool == 2 {
                    "Обведите участок мышью или сначала выполните OCR в режиме чтения. Корректор не удаляет исходные данные."
                } else if self.scan_ocr {
                    "Скан со скрытым текстом. Для видимой правки выберите «Корректор». Оригинал останется в PDF."
                } else {
                    "Абзац не найден. Для скана выберите «Корректор»."
                }.into();
                return;
            };
            self.selected = Some(Entry {
                token: entry.token,
                object: entry.object.clone(),
            });
            self.replacement = entry.object.text.clone();
            self.fonts = self.block_fonts.clone();
            self.caret_point = Some(point);
            self.qualified = (self.tool == 2).then_some(entry.token);
            self.scope = Scope::Object;
            self.grade = Grade::OriginalA;
            self.notice = if self.tool == 2 {
                "Белая заливка скроет участок. Оригинал останется в PDF."
            } else {
                "Сохраняем исходные шрифты. Выбор шрифта на панели меняет весь абзац."
            }
            .into();
            return;
        }
        let selected = self.catalog.iter().rev().find(|entry| {
            self.size
                .and_then(|size| object_rect(&entry.object, size))
                .is_some_and(|r| {
                    point.0 >= r.x
                        && point.0 <= r.x + r.width
                        && point.1 >= r.y
                        && point.1 <= r.y + r.height
                })
        });
        let Some(entry) = selected else {
            self.notice = "Здесь нет отдельного объекта. Нажмите непосредственно на текст.".into();
            return;
        };
        self.selected = Some(Entry {
            token: entry.token,
            object: entry.object.clone(),
        });
        self.replacement = entry.object.text.clone();
        if let Some((token, issue)) = &self.denied_object
            && *token == entry.token
        {
            self.fail(&issue.code.clone(), Scope::Object);
        } else if let Some(code) = object_reason(&entry.object) {
            self.fail(code, Scope::Object);
        } else {
            self.grade = Grade::Checking;
            self.scope = Scope::Object;
            self.notice = "Проверяем текст и шрифт…".into();
        }
    }
    fn request_proof(&mut self, key: Key, tx: &mpsc::Sender<WorkerRequest>) {
        let Some(entry) = self.selected.as_ref() else {
            return;
        };
        if key != entry.token.key || self.original_layout().is_none() {
            return;
        }
        let Some(size) = self.size.and_then(background_size) else {
            return;
        };
        let edit = paperflow_edit::paragraph::Edit {
            token: entry.token,
            expected: entry.object.text.clone(),
            text: self.replacement.clone(),
            style: Style {
                points: self.points(),
                rgb: self.rgb().filter(|_| self.color_changed()),
                offset: self.offset(),
                ..Style::default()
            },
            width: self.block_width,
            cover: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (reply, rx) = mpsc::channel();
        if tx
            .send(WorkerRequest::Edit {
                command: EditCommand::ParagraphProof {
                    edit,
                    size,
                    cancel: Arc::clone(&cancel),
                },
                reply,
            })
            .is_ok()
        {
            self.proof_request = Some(Pending {
                key,
                operation: Operation::Preview,
                cancel,
                reply: rx,
            });
        }
    }
    pub fn prepare(&mut self, key: Key, tx: &mpsc::Sender<WorkerRequest>) {
        if !self.can_prepare() {
            return;
        }
        self.live_due = None;
        self.proof_request = None;
        let entry = self.selected.as_ref().unwrap();
        if entry.token.key != key {
            return;
        }
        let token = entry.token;
        let expected = entry.object.text.clone();
        let replacement = self.replacement.clone();
        let style = Style {
            font: self.format_font.clone(),
            points: self.points(),
            rgb: self.color_changed().then(|| self.rgb().unwrap()),
            grow: true,
            offset: self.offset().filter(|v| *v != [0.0; 2]),
        };
        if self.tool != 0 {
            let edit = paperflow_edit::paragraph::Edit {
                token,
                expected,
                text: replacement,
                style,
                width: self.block_width,
                cover: (self.tool == 2).then_some(entry.object.bounds),
            };
            self.notice = "Проверяем абзац и соседние объекты…".into();
            self.send(key, Operation::Prepare, tx, |cancel| {
                EditCommand::ParagraphEdit { edit, cancel }
            });
            return;
        }
        let formatted = style.grow
            || self.format_font.is_some()
            || self.color_changed()
            || self
                .points()
                .is_some_and(|p| (p - entry.object.size).abs() > 0.0001);
        self.notice = "Проверяем изменения…".into();
        self.send(key, Operation::Prepare, tx, |cancel| {
            if formatted {
                EditCommand::PrepareFormatted {
                    token,
                    expected,
                    replacement,
                    style,
                    cancel,
                }
            } else {
                EditCommand::Prepare {
                    token,
                    expected,
                    replacement,
                    cancel,
                }
            }
        });
    }
    fn installed_fallback(&self) -> Option<i32> {
        let original = self.selected.as_ref()?.object.font.to_lowercase();
        let bold = original.contains("bold");
        let italic = original.contains("italic") || original.contains("oblique");
        self.fonts
            .iter()
            .enumerate()
            .filter(|(_, f)| f.token.is_installed())
            .min_by_key(|(_, f)| {
                let n = f.name.to_lowercase();
                let family = if original.contains("mono") || original.contains("cour") {
                    n.contains("cour") || n.contains("mono")
                } else if original.contains("roman")
                    || original.contains("times")
                    || original.contains("serif")
                {
                    n.contains("times") || n.contains("serif")
                } else {
                    n.contains("arial") || n.contains("sans")
                };
                usize::from(!family) * 100
                    + usize::from(bold != n.contains("bold")) * 10
                    + usize::from(italic != (n.contains("italic") || n.contains("oblique"))) * 5
            })
            .map(|(i, _)| i as i32 + 1)
    }
    pub fn commit(&mut self, key: Key, tx: &mpsc::Sender<WorkerRequest>) {
        if !self.can_commit() {
            return;
        }
        let candidate = self.candidate.unwrap();
        if candidate.base != key {
            return;
        }
        self.notice = "Применяем проверенное изменение…".into();
        self.send(key, Operation::Commit, tx, |cancel| EditCommand::Commit {
            candidate,
            cancel,
        });
    }
    pub fn prepare_annotation(
        &mut self,
        key: Key,
        size: PageSize,
        mark: paperflow_edit::annotation::Mark,
        tx: &mpsc::Sender<WorkerRequest>,
    ) -> bool {
        if !self.bound
            || self.blocked
            || self.busy()
            || self.changed_draft()
            || self.candidate.is_some()
        {
            return false;
        }
        self.annotating = true;
        self.selected = None;
        self.reset_format();
        self.qualified = None;
        self.issue = None;
        self.page = mark.page;
        self.size = Some(size);
        self.reply_preview = mark.reply_to.as_ref().map(|t| {
            (
                t.count,
                format!(
                    "Ответ → {} · {}",
                    crate::review_authors::display_name(&t.author),
                    mark.contents
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
            )
        });
        self.notice = if self.reply_preview.is_some() {
            "Проверяем связь ответа и положение значка…"
        } else {
            "Проверяем пометку…"
        }
        .into();
        self.send(key, Operation::Prepare, tx, |cancel| {
            EditCommand::PrepareAnnotation { key, mark, cancel }
        });
        true
    }
    pub fn prepare_annotation_update(
        &mut self,
        change: paperflow_edit::annotation::Change,
        size: PageSize,
        tx: &mpsc::Sender<WorkerRequest>,
    ) -> bool {
        if !self.bound
            || self.blocked
            || self.busy()
            || self.changed_draft()
            || self.candidate.is_some()
        {
            return false;
        }
        self.annotating = true;
        self.selected = None;
        self.reset_format();
        self.qualified = None;
        self.issue = None;
        self.page = change.token.page;
        self.annotation_offset = change.offset.filter(|o| *o != [0.0; 2]);
        self.size = Some(size);
        self.notice = "Проверяем изменение существующей пометки…".into();
        self.send(change.token.key, Operation::Prepare, tx, |cancel| {
            EditCommand::UpdateAnnotation { change, cancel }
        });
        true
    }
    pub fn prepare_annotation_removal(
        &mut self,
        token: paperflow_edit::annotation::Token,
        size: PageSize,
        tx: &mpsc::Sender<WorkerRequest>,
    ) -> bool {
        if !self.bound
            || self.blocked
            || self.busy()
            || self.changed_draft()
            || self.candidate.is_some()
        {
            return false;
        }
        self.annotating = true;
        self.selected = None;
        self.reset_format();
        self.qualified = None;
        self.issue = None;
        self.page = token.page;
        self.size = Some(size);
        self.removing_annotation = true;
        self.notice = "Проверяем удаление выбранной пометки…".into();
        self.send(token.key, Operation::Prepare, tx, |cancel| {
            EditCommand::RemoveAnnotation { token, cancel }
        });
        true
    }
    pub fn annotation_error(&mut self, code: &str) {
        self.fail(code, Scope::Replacement);
    }
    pub fn advanced(&mut self) {
        self.annotating = false;
        self.reply_preview = None;
        self.removing_annotation = false;
        self.annotation_offset = None;
        let history_direction = self.advancing_history.take();
        self.dirty = true;
        self.bound = true;
        self.selected = None;
        self.reset_format();
        self.qualified = None;
        self.issue = None;
        self.grade = Grade::AppliedA;
        self.scope = Scope::Replacement;
        if history_direction.is_some() {
            self.grade = Grade::Unchecked;
            self.scope = Scope::Document;
        }
        self.denied_page = None;
        self.denied_object = None;
        self.replacement.clear();
        self.candidate = None;
        self.image = None;
        self.catalog.clear();
        self.masks.clear();
        self.catalog_page = None;
        self.scan_ocr = false;
        self.pick = None;
        self.notice = "Изменение применено в сессии. Исходный файл не изменён.".into();
        if let Some(direction) = history_direction {
            self.notice = match direction {
                Direction::Undo => {
                    "Последнее применённое изменение отменено. Исходный файл не изменён."
                }
                Direction::Redo => "Отменённое изменение повторено. Исходный файл не изменён.",
            }
            .into();
        }
        if let Some(p) = &self.pending
            && !matches!(p.operation, Operation::Commit | Operation::History)
        {
            p.cancel.store(true, Ordering::Release);
        }
    }
    pub fn suspend_image(&mut self) {
        self.proof_request = None;
        self.proof = None;
        self.proof_layout = None;
        self.conflict = None;
        self.image = None;
        if self.background.take().is_some() && self.tool == 1 {
            self.qualified = None;
        }
        if self.candidate.is_some() {
            self.notice = "Правка отобразится при выборе вкладки.".into();
        }
    }
    fn request_preview(&mut self, key: Key, tx: &mpsc::Sender<WorkerRequest>) {
        let Some(candidate) = self.candidate else {
            return;
        };
        let Some(size) = self.size.and_then(preview_size) else {
            return;
        };
        let page = self.page;
        self.notice = "Обновляем страницу…".into();
        self.send(key, Operation::Preview, tx, |cancel| EditCommand::Preview {
            candidate,
            page,
            size,
            cancel,
        });
    }
    /// Poll all tabs, including inactive ones. Abandoned prepares are explicitly
    /// discarded even if publication won a race against cooperative cancellation.
    pub fn poll(
        &mut self,
        key: Key,
        guard: &mut ViewGuard,
        active: bool,
        tx: &mpsc::Sender<WorkerRequest>,
    ) -> bool {
        let mut changed = false;
        // Keystrokes drop the old receiver and cancel its private render. It
        // never blocks typing or participates in commit/undo bookkeeping.
        if let Some(request) = &self.proof_request {
            match request.reply.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {}
                result => {
                    self.proof_request = None;
                    if active && self.original_layout().is_some() && self.can_prepare() {
                        match result {
                            Ok(Ok(EditResult::ParagraphProof((frame, layout))))
                                if frame.key == key && frame.page == self.page =>
                            {
                                if let Some(proof) = &layout {
                                    self.notice = if proof.substitutes > 0 {
                                        format!(
                                            "Подобран шрифт для недостающих символов ({}) · Ctrl+Enter — применить.",
                                            proof.substitutes
                                        )
                                    } else {
                                        "Переносы проверены · Ctrl+Enter — применить.".into()
                                    };
                                }
                                self.conflict = None;
                                self.proof_layout = layout;
                                self.proof = Some(Image::from_rgba8(
                                    SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                                        &frame.pixels.rgba,
                                        frame.pixels.width,
                                        frame.pixels.height,
                                    ),
                                ));
                                changed = true;
                            }
                            Ok(Err(e))
                                if matches!(
                                    e.code,
                                    "paragraph_fit"
                                        | "paragraph_collision"
                                        | "system_font_missing_glyph"
                                        | "system_font_ambiguous_glyph"
                                        | "paragraph_output"
                                        | "paragraph_glyph"
                                        | "paragraph_notation"
                                        | "paragraph_reflow"
                                        | "paragraph_mapping"
                                        | "paragraph_bounds"
                                ) =>
                            {
                                self.fail_edit(&e, Scope::Replacement);
                                changed = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(ack) = self.commit_ack
            && key == ack.after
            && self.pending.is_none()
        {
            self.commit_ack = None;
            self.send(key, Operation::Summary, tx, |_| EditCommand::Summary {
                key,
            });
            changed = true;
        }
        let response = self
            .pending
            .as_ref()
            .and_then(|p| match p.reply.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(paperflow_edit::Error::new("worker_disconnected")))
                }
            });
        if let Some(result) = response {
            let request = self.pending.take().unwrap();
            let cancelled = request.cancel.load(Ordering::Acquire);
            let current = request.key == key;
            changed = true;
            match result {
                Ok(EditResult::Committed(event))
                    if matches!(request.operation, Operation::Commit | Operation::History) =>
                {
                    // This acknowledgement cannot rebind the UI guard. Wait for
                    // the primary VIEW event, even when it is behind a result burst.
                    self.commit_ack = Some(event);
                }
                Ok(EditResult::Prepared(candidate)) => {
                    self.candidate = Some(candidate);
                    if !current
                        || cancelled
                        || !(self.mode || self.annotating)
                        || candidate.base != key
                        || !guard.preview(candidate)
                    {
                        self.discard(guard, tx);
                    } else {
                        self.grade = Grade::CandidateA;
                        self.scope = Scope::Replacement;
                        self.notice = "Обновляем страницу…".into();
                    }
                }
                Ok(EditResult::Bound(summary)) if current => {
                    self.bound = true;
                    self.dirty = summary.dirty;
                    self.history = summary.history;
                    self.blocked = summary.conflicted;
                    self.grade = Grade::Unchecked;
                    self.scope = Scope::Document;
                    if summary.conflicted {
                        self.fail("source_conflicted", Scope::Document);
                    }
                    if !cancelled && self.issue.is_none() {
                        self.notice = if self.mode {
                            self.hint().into()
                        } else {
                            String::new()
                        };
                    }
                }
                Ok(EditResult::Paragraphs(catalog)) if current && !cancelled && self.mode => {
                    self.scan_ocr = catalog.scan_ocr;
                    self.catalog = catalog.entries;
                    self.block_fonts = catalog.fonts;
                    self.masks = catalog.masks;
                    self.catalog_page = Some(self.page);
                    if let Some(point) = self.pick.take() {
                        self.select_point(point);
                    }
                }
                Ok(EditResult::ParagraphBackground(token, frame))
                    if current && !cancelled && active && self.mode && self.tool == 1 =>
                {
                    if token.key == key
                        && frame.key == key
                        && frame.page == self.page
                        && frame.preview.is_none()
                        && self.selected.as_ref().is_some_and(|e| e.token == token)
                    {
                        self.background = Some(Image::from_rgba8(
                            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                                &frame.pixels.rgba,
                                frame.pixels.width,
                                frame.pixels.height,
                            ),
                        ));
                        self.qualified = Some(token);
                    }
                }
                Ok(EditResult::Catalog(entries)) if current && !cancelled && self.mode => {
                    if entries
                        .iter()
                        .all(|e| e.token.key == key && e.token.page == self.page)
                    {
                        self.scan_ocr = false;
                        self.catalog = entries;
                        self.catalog_page = Some(self.page);
                        if self
                            .catalog
                            .iter()
                            .all(|e| e.object.kind != "Text" || e.object.text.is_empty())
                        {
                            self.fail("no_standalone_text", Scope::Page);
                            self.denied_page = self.issue.clone().map(|i| (key, self.page, i));
                            self.pick = None;
                        } else if let Some(point) = self.pick.take() {
                            self.select_point(point);
                        }
                    }
                }
                Ok(EditResult::Assessed(token)) if current && !cancelled && self.mode => {
                    if request.operation == Operation::Assess {
                        self.assessed(token, key, Vec::new());
                    }
                }
                Ok(EditResult::FontChoices { token, fonts })
                    if current && !cancelled && self.mode =>
                {
                    if request.operation == Operation::Assess {
                        self.assessed(token, key, fonts);
                    }
                }
                Ok(EditResult::Preview(frame))
                    if current && !cancelled && (self.mode || self.annotating) =>
                {
                    if guard.accepts_frame(&frame)
                        && frame.preview == self.candidate
                        && frame.page == self.page
                    {
                        if active {
                            self.image = Some(Image::from_rgba8(
                                SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                                    &frame.pixels.rgba,
                                    frame.pixels.width,
                                    frame.pixels.height,
                                ),
                            ));
                        }
                        self.notice = if active {
                            if self.selected.is_none() {
                                "Сохраняем изменения…"
                            } else {
                                if self.tool!=0{"Проверьте переносы и пересечения с соседним текстом. «Применить» подтвердит правку."}
                                else{"Изменения на странице. Enter или «Готово» завершает правку."}
                            }
                        } else {
                            "Правка отобразится при выборе вкладки."
                        }
                        .into();
                    } else {
                        self.discard(guard, tx);
                        self.notice = "Документ изменился. Повторите правку.".into();
                    }
                }
                Ok(EditResult::Summary(summary)) if current => {
                    self.dirty = summary.dirty;
                    self.history = summary.history;
                    self.blocked = summary.conflicted;
                    if summary.conflicted {
                        self.fail("source_conflicted", Scope::Document);
                    }
                    if let Some(feedback) = self.save_failure.take() {
                        self.notice = if summary.conflicted {
                            format!("{feedback} {}", self.notice)
                        } else {
                            feedback
                        };
                    }
                }
                Ok(EditResult::Saved(receipt)) if current && receipt.key == key => {
                    // A publication may beat cancellation. Never hide a completed
                    // save merely because Esc was pressed just after the commit point.
                    let Operation::Save(mode) = request.operation else {
                        return true;
                    };
                    if mode != SaveMode::Detached {
                        self.dirty = false;
                        self.saved_copy = (mode == SaveMode::Copy).then(|| receipt.output.clone());
                    }
                    if receipt.source_changed {
                        self.fail("source_conflicted", Scope::Document);
                    }
                    self.notice = if mode == SaveMode::Library {
                        "PDF сохранён в библиотеке.".into()
                    } else {
                        format!(
                            "Копия сохранена и проверена: {}.",
                            display_path(&receipt.output)
                        )
                    };
                    if receipt.source_changed {
                        self.notice.push_str(
                            " Файл на диске изменился. Для дальнейшей правки откройте копию.",
                        );
                    } else if mode == SaveMode::Detached && self.dirty {
                        self.notice
                            .push_str(" Изменения в библиотеке ещё не сохранены.");
                    }
                    if let Some(path) = receipt.temporary_left {
                        self.notice.push_str(&format!(
                            " Остался временный файл «{}».",
                            display_path(&path)
                        ));
                    }
                }
                Err(error) if current => {
                    if request.operation == Operation::Prepare {
                        self.annotating = false;
                        self.reply_preview = None;
                    }
                    if let Operation::Save(mode) = request.operation {
                        self.notice = match (mode, error.code) {
                            (SaveMode::Library,"save_library_conflict") => format!("{} {}",save_error(error.code),error.detail),
                            (SaveMode::Library,"save_io_error" | "source_io_error" | "save_publish_error") =>
                                "Не удалось записать PDF в библиотеку. Проверьте права и свободное место или сохраните копию.".into(),
                            _ => save_error(error.code).into(),
                        };
                        self.save_failure = Some(self.notice.clone());
                        self.send(key, Operation::Summary, tx, |_| EditCommand::Summary {
                            key,
                        });
                        return true;
                    }
                    if request.operation == Operation::Prepare
                        && self.format_font.is_none()
                        && matches!(
                            error.code,
                            "type1_missing_glyph"
                                | "replacement_not_encodable"
                                | "missing_glyphs"
                                | "russian_requires_embedded_font"
                        )
                        && let Some(index) = self.installed_fallback()
                    {
                        let after = self.after_edit.take();
                        let finish = self.finish_text;
                        let queued = self.queued_text.take();
                        self.change_format(Some(index), None, guard, tx);
                        self.after_edit = after;
                        self.finish_text = finish;
                        self.queued_text = queued;
                        self.prepare(key, tx);
                        return true;
                    }
                    self.after_edit = None;
                    if request.operation == Operation::History {
                        self.advancing_history = None;
                    }
                    let context = match request.operation {
                        Operation::Begin | Operation::Summary => Scope::Document,
                        Operation::Catalog => Scope::Page,
                        Operation::Assess | Operation::Background => Scope::Object,
                        _ => Scope::Replacement,
                    };
                    if !cancelled && error.code != "cancelled" {
                        // Only details produced by limit and parser checks are
                        // kept; other details may quote document data.
                        self.issue_detail = matches!(
                            error.code,
                            "integrity_structure_exceeds_limit"
                                | "pdf_parse_error"
                                | "decoded_stream_or_filter_limit"
                        )
                        .then(|| (error.code.to_string(), error.detail.clone()));
                        if request.operation == Operation::Background && !self.changed_draft() {
                            self.selected = None;
                            self.replacement.clear();
                            self.reset_format();
                        }
                        self.fail_edit(&error, context);
                        if matches!(request.operation, Operation::Catalog | Operation::Assess)
                            && let Some(issue) = self.issue.clone()
                        {
                            if issue.scope == Scope::Page {
                                self.denied_page = Some((key, self.page, issue));
                            } else if issue.scope == Scope::Object {
                                self.denied_object =
                                    self.selected.as_ref().map(|s| (s.token, issue));
                            }
                        }
                    }
                    if matches!(request.operation, Operation::Preview | Operation::Commit)
                        || self.blocked
                    {
                        self.discard(guard, tx);
                    }
                    if request.operation == Operation::Begin {
                        self.mode = false;
                    }
                    if (cancelled || error.code == "cancelled") && self.issue.is_none() {
                        self.notice = "Неподтверждённая правка отменена.".into();
                        self.clear_assessment();
                    }
                }
                _ => {}
            }
        }
        if self.mode
            && !self.blocked
            && !self.busy()
            && (self.issue.is_none()
                || (self.tool == 1
                    && self
                        .issue
                        .as_ref()
                        .is_some_and(|i| i.recovery == Recovery::Text)))
            && self.qualified.is_none()
            && let Some(entry) = &self.selected
        {
            let token = entry.token;
            if self.tool == 1 {
                if active && self.candidate.is_none() {
                    if let Some(mask) = self.masks.iter().find(|m| m.token() == token).cloned()
                        && let Some(size) = self.size.and_then(background_size)
                    {
                        self.send(key, Operation::Background, tx, |cancel| {
                            EditCommand::ParagraphBackground { mask, size, cancel }
                        });
                    } else {
                        self.fail("native_selection_not_unique_or_stale", Scope::Object);
                    }
                    return true;
                }
            } else {
                let expected = entry.object.text.clone();
                self.send(key, Operation::Assess, tx, |cancel| {
                    EditCommand::FormatOptions {
                        token,
                        expected,
                        cancel,
                    }
                });
                changed = true;
            }
        }
        if active
            && (self.mode || self.annotating)
            && !self.blocked
            && !self.busy()
            && self.candidate.is_some()
            && self.image.is_none()
        {
            self.request_preview(key, tx);
            changed = true;
        }
        changed
    }
}

fn save_error(code: &str) -> &'static str {
    match code {
        "cancelled" => "Сохранение отменено до публикации. Правки остались в сессии.",
        "output_already_exists" => {
            "Файл с таким именем уже существует. Выберите новое имя; правки остались в сессии."
        }
        "save_library_path" => {
            "Проверьте папку подключённой библиотеки. Чтобы сохранить правки отдельно, нажмите Ctrl+Shift+S."
        }
        "save_library_links" => {
            "На этот PDF ведут несколько жёстких ссылок. Сохраните копию под новым именем."
        }
        "save_library_conflict" => "Во время записи PDF изменился. Сравните обе версии.",
        "save_library_unsupported" => "На этой платформе доступно только сохранение копии PDF.",
        "source_changed" => {
            "PDF изменён на диске. Чтобы оставить обе версии, сохраните копию по Ctrl+Shift+S."
        }
        "save_original_path" => {
            "Выберите другое имя: исходный файл не перезаписывается. Правки остались в сессии."
        }
        "save_invalid_name" => {
            "Укажите допустимое имя новой копии с расширением .pdf. Правки остались в сессии."
        }
        "save_source_busy" => {
            "Исходник занят другой программой. Закройте её доступ к файлу и повторите сохранение; правки остались в сессии."
        }
        "save_validation_failed" | "save_bytes_mismatch" => {
            "Копия не прошла проверку и не опубликована. Правки остались в сессии; можно повторить сохранение."
        }
        "save_publish_error" => {
            "Не удалось опубликовать копию. Проверьте доступ и свободное место или выберите другую папку. Правки остались в сессии."
        }
        "save_pending_candidate" => "Сначала завершите или отмените правку, затем сохраните копию.",
        _ => {
            "Не удалось сохранить копию. Проверьте папку, доступ и свободное место. Правки остались в сессии; повторите сохранение."
        }
    }
}

fn background_size(size: PageSize) -> Option<(u16, u16)> {
    preview_size(size)?;
    let scale = 2048. / size.width.max(size.height);
    Some((
        (size.width * scale).round().clamp(1., 2048.) as u16,
        (size.height * scale).round().clamp(1., 2048.) as u16,
    ))
}

pub fn preview_size(size: PageSize) -> Option<(u16, u16)> {
    if !size.width.is_finite()
        || !size.height.is_finite()
        || size.width <= 0.0
        || size.height <= 0.0
    {
        return None;
    }
    let scale = (1600.0 / size.width.max(size.height)).min(2.0);
    Some((
        (size.width * scale).round().clamp(1.0, 1600.0) as u16,
        (size.height * scale).round().clamp(1.0, 1600.0) as u16,
    ))
}
pub fn object_rect(object: &paperflow_edit::session::Object, size: PageSize) -> Option<TextRect> {
    let [left, bottom, right, top] = object.bounds;
    if !size.width.is_finite()
        || !size.height.is_finite()
        || size.width <= 0.0
        || size.height <= 0.0
    {
        return None;
    }
    TextRect::clipped(
        left / size.width,
        (size.height - top) / size.height,
        (right - left) / size.width,
        (top - bottom) / size.height,
    )
}
fn object_reason(object: &paperflow_edit::session::Object) -> Option<&'static str> {
    if object.kind != "Text" {
        return Some("not_root_text");
    }
    if !paperflow_edit::supported_text(&object.text) {
        return Some("unqualified_request_text");
    }
    if object.transparent || object.render_mode != "FilledUnstroked" {
        return Some("transparency_or_render_mode");
    }
    if !object.size.is_finite()
        || !(1.0..=144.0).contains(&object.size)
        || !object.matrix.iter().all(|n| n.is_finite())
        || object.matrix[0] <= 0.0
        || object.matrix[3] <= 0.0
        || object.matrix[1].abs() > 0.0001
        || object.matrix[2].abs() > 0.0001
    {
        return Some("object_transform_or_bounds");
    }
    None
}
