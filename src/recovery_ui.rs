use crate::{
    AppWindow,
    document_worker::WorkerRequest,
    recovery::{Info, Sink},
    win_path::display_path,
};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, atomic::AtomicBool, mpsc},
};
fn run_nanos(id: &str) -> Option<u128> {
    u128::from_str_radix(id.split_once('-')?.0, 16).ok()
}
fn session_time(id: &str) -> String {
    let Some(nanos) = run_nanos(id) else {
        return "время сеанса не указано".into();
    };
    let seconds = nanos / 1_000_000_000;
    if seconds > 253402300799 {
        return "время сеанса не указано".into();
    }
    let z = (seconds / 86400) as i64 + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    let time = seconds % 86400;
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{:03} UTC",
        time / 3600,
        time / 60 % 60,
        time % 60,
        nanos / 1_000_000 % 1000
    )
}
struct Pending {
    reply: mpsc::Receiver<paperflow_edit::Result<paperflow_edit::session::RecoveryReceipt>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
pub struct State {
    sink: Sink,
    directory: Option<PathBuf>,
    entries: Vec<Info>,
    pending: Option<Pending>,
    message: Option<(String, bool)>,
}
impl State {
    pub fn new(sink: Sink, directory: Option<PathBuf>) -> Self {
        Self {
            sink,
            directory,
            entries: Vec::new(),
            pending: None,
            message: None,
        }
    }
    fn details(&self, ui: &AppWindow) {
        let entry = usize::try_from(ui.get_recovery_index())
            .ok()
            .and_then(|i| self.entries.get(i));
        ui.set_recovery_available(entry.is_some());
        ui.set_recovery_details(entry.map(|i|format!("Источник: {}\n\nСеанс: {}\nПодтверждённая PDF-версия: {} КиБ\n\nДаже если исходник изменён или пропал, можно сохранить проверенную копию под новым именем.",display_path(&i.source),session_time(&i.token.id),i.bytes.div_ceil(1024))).unwrap_or_default().into());
    }
    fn poll_restore(&mut self) -> Option<PathBuf> {
        let mut opened = None;
        let response = self
            .pending
            .as_ref()
            .and_then(|pending| match pending.reply.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(paperflow_edit::Error::new("recovery_worker_gone")))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = response {
            self.pending = None;
            match result {
                Ok(receipt) => {
                    self.message = Some((
                        format!(
                            "Копия сохранена: {}. {}{}",
                            receipt.output.display(),
                            if receipt.source_changed {
                                "Исходник изменён или недоступен. "
                            } else {
                                ""
                            },
                            if receipt.temporary_left.is_some() {
                                "Временный файл не удалось убрать."
                            } else {
                                ""
                            }
                        ),
                        false,
                    ));
                    opened = Some(receipt.output);
                }
                Err(e) => {
                    self.message = Some((
                        match e.code {
                            "output_already_exists" => {
                                "Файл с этим именем уже существует. Выберите новое имя.".into()
                            }
                            "save_original_path" => {
                                "Выберите имя, отличное от исходного PDF.".into()
                            }
                            "recovery_snapshot_invalid" => {
                                "Снимок изменён, повреждён или недоступен. Откройте список заново."
                                    .into()
                            }
                            "recovery_check_output" => {
                                "Сбой при восстановлении. Проверьте выбранный файл. Повторная запись не выполнялась."
                                    .into()
                            }
                            _ => format!(
                                "Копия не создана: {}. Снимок сохранён; можно повторить попытку.",
                                e.code
                            ),
                        },
                        true,
                    ))
                }
            }
        }
        opened
    }

    pub fn poll(&mut self, ui: &AppWindow) -> Option<PathBuf> {
        let opened = self.poll_restore();
        if opened.is_some() {
            ui.set_recovery_open(false);
        }
        let status = self.sink.status();
        if status.entries != self.entries && self.pending.is_none() {
            let selected = usize::try_from(ui.get_recovery_index())
                .ok()
                .and_then(|i| self.entries.get(i))
                .map(|i| i.token.clone());
            self.entries = status.entries;
            ui.set_recovery_items(ModelRc::new(VecModel::from(
                self.entries
                    .iter()
                    .map(|i| {
                        format!(
                            "{} · {} · {} КиБ",
                            i.source.file_name().unwrap_or_default().to_string_lossy(),
                            session_time(&i.token.id),
                            i.bytes.div_ceil(1024)
                        )
                        .into()
                    })
                    .collect::<Vec<slint::SharedString>>(),
            )));
            ui.set_recovery_index(
                selected
                    .and_then(|t| self.entries.iter().position(|i| i.token == t))
                    .unwrap_or_else(|| {
                        self.entries
                            .iter()
                            .enumerate()
                            .max_by_key(|(_, i)| run_nanos(&i.token.id).unwrap_or(0))
                            .map_or(0, |(index, _)| index)
                    }) as i32,
            );
            ui.set_recovery_delete_confirm(false);
        }
        ui.set_recovery_count(self.entries.len() as i32);
        ui.set_recovery_busy(self.pending.is_some());
        ui.set_recovery_attention(status.attention || self.message.as_ref().is_some_and(|m| m.1));
        ui.set_recovery_checkpoint_notice(if status.attention {
            status.notice.as_str().into()
        } else if status.pending {
            "Обрабатываем резервные снимки…".into()
        } else {
            status.notice.as_str().into()
        });
        ui.set_recovery_notice(
            if status.attention {
                status.notice
            } else {
                self.message
                    .as_ref()
                    .map(|m| m.0.clone())
                    .unwrap_or_else(|| {
                        if status.pending {
                            "Обрабатываем резервные снимки…".into()
                        } else {
                            status.notice
                        }
                    })
            }
            .into(),
        );
        self.details(ui);
        opened
    }
}
fn request_restore(
    state: &RefCell<State>,
    tx: &mpsc::Sender<WorkerRequest>,
    selected: impl Fn() -> Option<usize>,
    dialog: impl FnOnce(&Info) -> Option<PathBuf>,
) -> bool {
    let Some(index) = selected() else {
        return false;
    };
    let (directory, entry) = {
        let s = state.borrow();
        let (Some(directory), Some(entry)) = (&s.directory, s.entries.get(index)) else {
            return false;
        };
        if s.pending.is_some() {
            return false;
        }
        (directory.clone(), entry.clone())
    };

    // The native dialog may pump events, including poll and selection changes.
    let Some(output) = dialog(&entry) else {
        return false;
    };
    let Some(index) = selected() else {
        return false;
    };
    let mut s = state.borrow_mut();
    if s.pending.is_some()
        || s.directory.as_ref() != Some(&directory)
        || s.entries.get(index) != Some(&entry)
    {
        return false;
    }
    let (reply, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    if tx
        .send(WorkerRequest::RecoverCopy {
            directory,
            token: entry.token,
            output,
            cancel: Arc::clone(&cancel),
            reply,
        })
        .is_ok()
    {
        s.pending = Some(Pending { reply: rx, cancel });
        s.message = None;
        true
    } else {
        s.message = Some(("Поток PDF недоступен; снимок сохранён.".into(), true));
        false
    }
}

pub fn install(window: &AppWindow, state: &Rc<RefCell<State>>, tx: &mpsc::Sender<WorkerRequest>) {
    {
        let weak = window.as_weak();
        let state = Rc::clone(state);
        window.on_open_recovery(move || {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut state = state.borrow_mut();
                    state.message = None;
                    state.poll(&ui);
                }
                ui.set_recovery_delete_confirm(false);
                ui.set_recovery_open(true);
                ui.invoke_focus_recovery_cancel();
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(state);
        window.on_recovery_select(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.set_recovery_delete_confirm(false);
                state.borrow().details(&ui);
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_recovery_close(move || {
            if let Some(ui) = weak.upgrade()
                && !ui.get_recovery_busy()
            {
                if ui.get_recovery_delete_confirm() {
                    ui.set_recovery_delete_confirm(false);
                } else {
                    ui.set_recovery_open(false);
                    ui.invoke_focus_document();
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(state);
        window.on_recovery_erase(move || {
            if let Some(ui) = weak.upgrade()
                && !ui.get_recovery_busy()
            {
                if !ui.get_recovery_delete_confirm() {
                    ui.set_recovery_delete_confirm(true);
                    ui.invoke_focus_recovery_cancel();
                    return;
                }
                let mut s = state.borrow_mut();
                if let Some(entry) = usize::try_from(ui.get_recovery_index())
                    .ok()
                    .and_then(|i| s.entries.get(i))
                {
                    s.sink.clear(entry.token.clone());
                    s.message = None;
                }
                drop(s);
                ui.set_recovery_delete_confirm(false);
            }
        });
    }
    {
        let state = Rc::clone(state);
        let tx = tx.clone();
        window.on_recovery_retry(move || {
            state.borrow_mut().message = None;
            let _ = tx.send(WorkerRequest::RetryRecovery);
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(state);
        let tx = tx.clone();
        window.on_recovery_restore(move || {
            let Some(ui) = weak.upgrade() else { return };
            let selected = || {
                if ui.window().is_visible()
                    && ui.get_recovery_open()
                    && ui.get_recovery_available()
                    && !ui.get_recovery_busy()
                    && !ui.get_recovery_delete_confirm()
                {
                    usize::try_from(ui.get_recovery_index()).ok()
                } else {
                    None
                }
            };
            if request_restore(&state, &tx, selected, |entry| {
                let name = format!(
                    "{}-восстановлено.pdf",
                    entry
                        .source
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                );
                rfd::FileDialog::new()
                    .set_title("Восстановить PDF в новую копию — Digamma")
                    .add_filter("PDF", &["pdf"])
                    .set_file_name(name)
                    .save_file()
            }) {
                ui.set_recovery_busy(true);
            }
        });
    }
}
