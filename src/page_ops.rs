//! Independent, non-destructive PDF page export. All parsing runs off the UI thread.
use crate::{AppWindow, DocumentFormat, DocumentSession, PagePart, PageWindow};
use paperflow_edit::{
    Error,
    page_ops::{self, Part},
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
};

fn label(path: &Path) -> slint::SharedString {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .as_ref()
        .into()
}
fn row(path: &Path) -> PagePart {
    PagePart {
        label: label(path),
        location: crate::inspector::display_path(path).into(),
        range_text: "*".into(),
        rotation: 0,
    }
}
fn problem(ui: &PageWindow, message: impl Into<slint::SharedString>) {
    ui.set_busy(false);
    ui.set_saved(false);
    ui.set_problem(true);
    ui.set_status(message.into());
}
fn reason(e: Error) -> String {
    let message = match e.code {
        "owner_password" => {
            "Пароль должен содержать минимум 8 символов и занимать до 127 байт UTF-8."
        }
        "protection_failed" => "Не удалось создать или проверить защищённую копию.",
        "split_failed" => return e.detail,
        "page_range" => "Проверьте номера страниц. Пример выбора — 1, 3–5. Все страницы — *.",
        "page_order" => "Число или порядок страниц изменились. Откройте PDF заново.",
        "page_duplicate" => {
            "Номер повторяется. Для дублирования добавьте PDF ещё раз отдельной строкой."
        }
        "page_input_size" => "Недостаточно памяти для обработки исходного PDF.",
        "page_total_size" => "Для объединения этих файлов недостаточно памяти.",
        "page_rotation" => "Исходный угол поворота должен быть кратен 90°.",
        "page_open" | "page_changed" | "save_source_busy" => {
            "Не удалось прочитать файл. Проверьте путь и закройте другие программы, изменяющие PDF."
        }
        "page_link_loss" => {
            "Ссылка ведёт на исключённую страницу. Добавьте её в диапазон или разрешите пропуск ссылок."
        }
        "page_catalog_loss" => {
            "В документе есть закладки или метки страниц. Для сборки разрешите их пропуск."
        }
        "page_features" | "page_cross_reference" => {
            "Сборка может нарушить связи, формы, слои или структуру PDF. Этот файл можно попробовать повернуть целиком."
        }
        "page_link" => "Не удалось проверить внутреннюю ссылку в выбранном диапазоне.",
        "encrypted_document" | "signature_present" => {
            "Защищённые и подписанные PDF не поддерживаются."
        }
        "save_original_path" | "output_already_exists" | "save_invalid_name" => {
            "Укажите свободное имя с расширением .pdf. Перезапись исключена."
        }
        "save_publish_error" | "save_io_error" => {
            "Не удалось записать копию. Проверьте имя и права на папку."
        }
        "candidate_bytes_limit" => "Для сборки копии недостаточно памяти. Выберите меньше страниц.",
        "too_many_pdf_objects" => "Слишком много объектов PDF. Выберите меньше файлов.",
        _ => "Не удалось проверить структуру PDF. Копия не создана.",
    };
    if let Ok(index) = e.detail.parse::<usize>() {
        format!("Файл {index} · {message}")
    } else {
        message.into()
    }
}

pub(crate) struct Source {
    path: PathBuf,
    current: usize,
    count: usize,
    order: Vec<usize>,
}
pub(crate) fn source(s: &DocumentSession, use_order: bool) -> Result<Source, &'static str> {
    if s.format != Some(DocumentFormat::Pdf) || s.count == 0 {
        return Err("Сначала откройте PDF.");
    }
    if s.editor.at_risk() || s.editor.busy() || s.context.at_risk() {
        return Err("Завершите или отмените правку и сохраните PDF перед управлением страницами.");
    }
    Ok(Source {
        path: s
            .editor
            .saved_copy
            .clone()
            .unwrap_or_else(|| s.path.clone()),
        current: s.current_page.max(1),
        count: s.count,
        order: if use_order {
            s.thumbnails.order.clone()
        } else {
            Vec::new()
        },
    })
}

pub(crate) fn show(
    app: &AppWindow,
    source: Source,
    open: impl Fn(PathBuf) + 'static,
) -> Result<(), slint::PlatformError> {
    let ui = PageWindow::new()?;
    ui.set_surface_effects(app.get_surface_effects());
    ui.set_dark(app.get_saved_dark());
    ui.set_accent(app.get_saved_accent());
    ui.invoke_apply_theme();
    ui.set_total(source.count as i32);
    ui.set_current(source.current as i32);
    if !source.order.is_empty() {
        ui.set_order_summary(
            source
                .order
                .iter()
                .map(|n| (n + 1).to_string())
                .collect::<Vec<_>>()
                .join(", ")
                .into(),
        );
        ui.set_mode(5);
    }
    ui.set_first(source.current.to_string().into());
    ui.set_second(
        if source.current == 1 && source.count > 1 {
            "2"
        } else {
            "1"
        }
        .into(),
    );
    if source.count > 1 {
        ui.set_ranges(format!("1; 2–{}", source.count).into());
    }
    ui.set_turn_range(source.current.to_string().into());
    ui.set_filename(label(&source.path));
    ui.set_location(crate::inspector::display_path(&source.path).into());
    let paths = Rc::new(RefCell::new(vec![source.path.clone()]));
    ui.set_parts(ModelRc::new(VecModel::from(vec![row(&source.path)])));
    let weak = ui.as_weak();
    ui.on_reset_status(move || {
        if let Some(ui) = weak.upgrade()
            && !ui.get_busy()
        {
            ui.set_status("".into());
            ui.set_saved(false);
            ui.set_problem(false);
        }
    });
    let weak = ui.as_weak();
    let files = paths.clone();
    ui.on_add(move || {
        let Some(ui) = weak.upgrade() else { return };
        if let Some(added) = rfd::FileDialog::new()
            .set_title("Добавить PDF в сборку")
            .add_filter("PDF", &["pdf"])
            .pick_files()
        {
            let mut rows: Vec<_> = ui.get_parts().iter().collect();
            rows.extend(added.iter().map(|p| row(p)));
            files.borrow_mut().extend(added);
            ui.set_parts(ModelRc::new(VecModel::from(rows)));
            ui.invoke_reset_status();
        }
    });
    let weak = ui.as_weak();
    let files = paths.clone();
    ui.on_action(move |index, action| {
        let Some(ui) = weak.upgrade() else { return };
        let mut rows: Vec<_> = ui.get_parts().iter().collect();
        let i = index as usize;
        let j = (index + action) as usize;
        if rows.len() < 2 || i >= rows.len() || j >= rows.len() {
            return;
        }
        if action == 0 {
            rows.remove(i);
            files.borrow_mut().remove(i);
        } else {
            rows.swap(i, j);
            files.borrow_mut().swap(i, j);
        }
        ui.set_parts(ModelRc::new(VecModel::from(rows)));
        ui.invoke_reset_status();
    });
    let last = Arc::new(Mutex::new(None::<PathBuf>));
    let saved = last.clone();
    let weak = ui.as_weak();
    ui.on_open_copy(move || {
        if let Some(ui) = weak.upgrade()
            && ui.get_saved()
        {
            let path = saved.lock().unwrap().clone();
            if let Some(path) = path {
                open(path);
                let _ = ui.hide();
            }
        }
    });
    let weak = ui.as_weak();
    ui.on_save(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        let mode = ui.get_mode();
        let assemble = ui.get_assemble();
        let password = ui.get_owner().to_string();
        if mode == 4
            && (password != ui.get_repeat_owner().as_str()
                || password.trim().chars().count() < 8
                || password.len() > 127)
        {
            problem(
                &ui,
                "Введите одинаковые пароли от 8 символов до 127 байт UTF-8.",
            );
            return;
        }
        let source_path = source.path.clone();
        let mut order = source.order.clone();
        let parts: Vec<Part> = if assemble {
            paths
                .borrow()
                .iter()
                .zip(ui.get_parts().iter())
                .map(|(path, r)| Part {
                    path: path.clone(),
                    range: r.range_text.to_string(),
                    turns: r.rotation,
                })
                .collect()
        } else if mode == 2 {
            let groups = ui.get_ranges();
            let ranges: Vec<_> = groups.split(';').map(str::trim).collect();
            if ranges.len() < 2
                || ranges
                    .iter()
                    .any(|g| page_ops::selection(g, source.count).is_err())
            {
                problem(
                    &ui,
                    "Проверьте номера и укажите хотя бы две группы через точку с запятой.",
                );
                return;
            }
            ranges
                .into_iter()
                .map(|g| Part {
                    path: source.path.clone(),
                    range: g.into(),
                    turns: 0,
                })
                .collect()
        } else if mode == 3 {
            let number = |s: slint::SharedString| {
                s.trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|i| (1..=source.count).contains(i))
            };
            let (Some(a), Some(b)) = (number(ui.get_first()), number(ui.get_second())) else {
                problem(&ui, "Номер страницы за пределами документа.");
                return;
            };
            if a == b {
                problem(&ui, "Укажите разные страницы.");
                return;
            }
            order = (0..source.count).collect();
            order.swap(a - 1, b - 1);
            Vec::new()
        } else if mode == 4 || mode == 5 {
            Vec::new()
        } else {
            let range = ui.get_turn_range().to_string();
            if let Err(e) = page_ops::selection(&range, source.count) {
                problem(&ui, reason(e));
                return;
            }
            vec![Part {
                path: source.path.clone(),
                range,
                turns: ui.get_turn_index(),
            }]
        };
        let stem = source
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        let suffix = ["поворот", "сборка", "часть", "порядок", "защита", "порядок"][mode as usize];
        let stem = stem.to_string();
        let mut out = if mode == 2 {
            let Some(folder) = rfd::FileDialog::new()
                .set_title("Папка для частей PDF")
                .pick_folder()
            else {
                return;
            };
            folder
        } else {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Сохранить новый PDF")
                .add_filter("PDF", &["pdf"])
                .set_file_name(format!("{stem} — {suffix}.pdf"))
                .save_file()
            else {
                return;
            };
            path
        };
        if mode != 2 && out.extension().is_none() {
            out.set_extension("pdf");
        }
        ui.set_owner("".into());
        ui.set_repeat_owner("".into());
        let allow = ui.get_allow_loss();
        ui.invoke_reset_status();
        ui.set_busy(true);
        ui.set_status("Проверяем страницы и записываем копию…".into());
        let target = ui.as_weak();
        let receipt = last.clone();
        let spawned = std::thread::Builder::new()
            .name("pdf-page-export".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    if mode == 3 || mode == 5 {
                        return page_ops::reorder(&source_path, &order, &out);
                    }
                    if mode == 4 {
                        return page_ops::protect(&source_path, &out, &password);
                    }
                    if mode != 2 {
                        return page_ops::export(&parts, mode == 0, allow, &out);
                    }
                    let paths: Vec<_> = (1..=parts.len())
                        .map(|i| out.join(format!("{stem} — часть {i:03}.pdf")))
                        .collect();
                    if paths.iter().any(|p| p.try_exists().unwrap_or(true)) {
                        return Err(Error::new("output_already_exists"));
                    }
                    let mut report = page_ops::Export {
                        output: paths[0].clone(),
                        pages: 0,
                        skipped_links: 0,
                    };
                    for (i, (part, dest)) in parts.iter().zip(&paths).enumerate() {
                        let saved =
                            page_ops::export(std::slice::from_ref(part), false, allow, dest)
                                .map_err(|e| {
                                    Error::detail(
                                        "split_failed",
                                        format!(
                                            "Сохранено частей {i} из {}. {}",
                                            parts.len(),
                                            reason(e)
                                        ),
                                    )
                                })?;
                        report.pages += saved.pages;
                        report.skipped_links += saved.skipped_links;
                    }
                    Ok(report)
                })
                .unwrap_or_else(|_| Err(Error::new("page_validation")));
                let _ = target.upgrade_in_event_loop(move |ui| {
                    ui.set_busy(false);
                    match result {
                        Ok(done) => {
                            let skipped = if done.skipped_links > 0 {
                                format!(" · Пропущено ссылок — {}", done.skipped_links)
                            } else {
                                String::new()
                            };
                            ui.set_status(
                                format!(
                                    "Сохранено · Страниц — {}{skipped}\n{}",
                                    done.pages,
                                    crate::inspector::display_path(&done.output)
                                )
                                .into(),
                            );
                            *receipt.lock().unwrap() = Some(done.output);
                            ui.set_saved(true);
                        }
                        Err(e) => problem(&ui, reason(e)),
                    }
                });
            });
        if spawned.is_err() {
            problem(&ui, "Не удалось запустить обработку PDF.");
        }
    });
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        if weak.upgrade().is_some_and(|ui| ui.get_busy()) {
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            slint::CloseRequestResponse::HideWindow
        }
    });
    ui.show()
}
