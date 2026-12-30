//! Export only the loaded document raster or its text layer, never UI overlays.
use crate::{AppWindow, DocumentSession, TabManager};
use slint::{ComponentHandle, Model, Rgba8Pixel, SharedPixelBuffer};
use std::{
    cell::{Cell, RefCell},
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    thread::{self, JoinHandle},
};

type Raster = SharedPixelBuffer<Rgba8Pixel>;
enum Page {
    Text(String),
    Image(Raster),
}

fn capture(s: &DocumentSession, txt: bool) -> Result<(Page, String), String> {
    let n = s.current_page;
    let i = n.checked_sub(1).ok_or("Откройте страницу.")?;
    if s.editor.busy() || s.editor.changed_draft() || s.editor.candidate.is_some() {
        return Err("Сначала завершите текущую правку.".into());
    }
    let row = s
        .pages
        .row_data(i)
        .filter(|r| r.loaded)
        .ok_or("Страница загружается. Повторите после загрузки.")?;
    let name = format!(
        "{} — стр. {n}",
        s.path.file_stem().unwrap_or_default().to_string_lossy()
    );
    let page = if txt {
        let layout=s.selection.layouts.get(&i).and_then(|r|r.as_ref().ok()).and_then(Option::as_ref)
            .filter(|t|!t.text.trim().is_empty()).ok_or("Нет доступного текста. Дождитесь загрузки текстового слоя. Для сканов без текста потребуется OCR.")?;
        Page::Text(layout.text.clone())
    } else {
        Page::Image(
            row.bitmap
                .to_rgba8()
                .ok_or("Не удалось получить растр страницы.")?,
        )
    };
    Ok((page, name))
}

fn snapshot(tabs: &RefCell<TabManager>, txt: bool) -> Result<(Page, String), String> {
    let tabs = tabs.borrow();
    capture(tabs.active().ok_or("Нет документа")?, txt)
}

fn prepare(
    tabs: &RefCell<TabManager>,
    txt: bool,
    dialog: impl FnOnce(&str, &str) -> Option<PathBuf>,
) -> Result<Option<(Page, PathBuf)>, String> {
    let (page, name) = snapshot(tabs, txt)?;
    let ext = if txt { "txt" } else { "png" };
    let Some(mut out) = dialog(&name, ext) else {
        return Ok(None);
    };
    if out.extension().is_none() {
        out.set_extension(ext);
    }
    if !out.extension().is_some_and(|x| x.eq_ignore_ascii_case(ext)) {
        return Err(format!("Выберите имя с расширением .{ext}."));
    }
    Ok(Some((page, out)))
}

fn choose_file(name: &str, ext: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("Экспорт текущей страницы")
        .add_filter(ext, &[ext])
        .set_file_name(format!("{name}.{ext}"))
        .save_file()
}

pub(crate) fn persist(
    out: &Path,
    write: impl FnOnce(&mut File) -> Result<(), String>,
) -> Result<(), String> {
    let mut tmp = tempfile::NamedTempFile::new_in(out.parent().ok_or("Выберите папку.")?)
        .map_err(|e| e.to_string())?;
    write(tmp.as_file_mut())?;
    tmp.as_file().sync_all().map_err(|e| e.to_string())?;
    tmp.persist_noclobber(out)
        .map_err(|e| format!("Выберите свободное имя файла. {}", e.error))?;
    Ok(())
}

fn save(page: Page, out: &Path) -> Result<(), String> {
    persist(out, |file| match page {
        Page::Text(text) => file.write_all(text.as_bytes()).map_err(|e| e.to_string()),
        Page::Image(pixels) => {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(file)
                .write_image(
                    pixels.as_bytes(),
                    pixels.width(),
                    pixels.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|e| e.to_string())
        }
    })
}

#[derive(Default)]
pub(crate) struct Exporter {
    choosing: Cell<bool>,
    worker: RefCell<Option<JoinHandle<()>>>,
}

impl Exporter {
    pub(crate) fn start<T: Send + 'static>(
        &self,
        ui: &AppWindow,
        prepare: impl FnOnce() -> Result<Option<(T, PathBuf)>, String>,
        write: impl FnOnce(T, &Path) -> Result<(), String> + Send + 'static,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<(), String> {
        if self.choosing.get()
            || self
                .worker
                .borrow()
                .as_ref()
                .is_some_and(|w| !w.is_finished())
        {
            return Err("Дождитесь завершения экспорта.".into());
        }
        // Reserve before capture and allow the dialog to pump other UI events.
        self.choosing.set(true);
        let job = prepare();
        self.choosing.set(false);
        let Some((page, out)) = job? else {
            return Ok(());
        };
        if !ui.window().is_visible() {
            return Ok(());
        }
        let weak = ui.as_weak();
        let worker = thread::Builder::new()
            .name("paperflow-export".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write(page, &out)))
                        .unwrap_or_else(|_| Err("Не удалось экспортировать документ.".into()));
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    if ui.window().is_visible() {
                        done(result);
                    }
                });
            })
            .map_err(|e| format!("Не удалось начать экспорт. {e}"))?;
        self.worker.replace(Some(worker));
        Ok(())
    }
}

impl Drop for Exporter {
    fn drop(&mut self) {
        // At shutdown finish publication or temp-file cleanup. The worker never waits for the UI.
        if let Some(worker) = self.worker.get_mut().take() {
            let _ = worker.join();
        }
    }
}

fn report(result: Result<(), String>) {
    if let Err(message) = result {
        rfd::MessageDialog::new()
            .set_title("Digamma · Текущая страница")
            .set_description(message)
            .show();
    }
}

pub fn install(window: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = window.as_weak();
    let tabs = tabs.clone();
    let exporter = Exporter::default();
    window.on_output_page(move |action| {
        let Some(ui) = weak.upgrade() else { return };
        let result = if action == 2 {
            snapshot(&tabs, false).and_then(|(page, _)| {
                #[cfg(not(windows))]
                let _ = page;
                #[cfg(windows)]
                if let Page::Image(pixels) = page {
                    return print(&ui, pixels);
                }
                Err("Печать доступна в Windows.".into())
            })
        } else {
            exporter.start(
                &ui,
                || prepare(&tabs, action == 1, choose_file),
                save,
                report,
            )
        };
        if ui.window().is_visible() {
            report(result);
        }
    });
}

#[cfg(windows)]
fn print(ui: &AppWindow, mut pixels: Raster) -> Result<(), String> {
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };
    use windows_sys::Win32::{
        Foundation::GlobalFree, Graphics::Gdi::*, Storage::Xps::*, UI::Controls::Dialogs::*,
    };
    let owner = ui
        .window()
        .with_winit_window(|w| {
            if let RawWindowHandle::Win32(raw) = w.window_handle().ok()?.as_raw() {
                Some(raw.hwnd.get())
            } else {
                None
            }
        })
        .flatten()
        .ok_or("Окно печати недоступно.")?;
    let mut dialog = PRINTDLGW {
        lStructSize: std::mem::size_of::<PRINTDLGW>() as u32,
        hwndOwner: owner as _,
        Flags: PD_RETURNDC
            | PD_NOSELECTION
            | PD_NOPAGENUMS
            | PD_USEDEVMODECOPIESANDCOLLATE
            | PD_HIDEPRINTTOFILE,
        nMinPage: 1,
        nMaxPage: 1,
        nFromPage: 1,
        nToPage: 1,
        nCopies: 1,
        ..Default::default()
    };
    // SAFETY: the owner lives through this modal call. The dialog owns no input
    // buffers and returns two global memory blocks and a caller-owned printer DC.
    let (ok, code) = unsafe {
        let ok = PrintDlgW(&mut dialog) != 0;
        let code = if ok { 0 } else { CommDlgExtendedError() };
        if !dialog.hDevMode.is_null() {
            GlobalFree(dialog.hDevMode);
        }
        if !dialog.hDevNames.is_null() {
            GlobalFree(dialog.hDevNames);
        }
        (ok, code)
    };
    let dc = dialog.hDC;
    if !ok || dc.is_null() {
        if !dc.is_null() {
            unsafe {
                DeleteDC(dc);
            }
        }
        if !ok && code == 0 {
            return Ok(());
        }
        return Err(format!("Не удалось открыть диалог печати ({code})."));
    }
    let (w, h) = (pixels.width() as i32, pixels.height() as i32);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    for p in pixels.make_mut_bytes().as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let doc = DOCINFOW {
        cbSize: std::mem::size_of::<DOCINFOW>() as i32,
        lpszDocName: windows_sys::w!("Digamma"),
        ..Default::default()
    };
    // SAFETY: top-down BGRA with width*4 byte stride, pixels and DOCINFO
    // remain live until the driver consumes them. No job before PrintDlgW OK.
    let printed = unsafe {
        let pw = GetDeviceCaps(dc, HORZRES as i32);
        let ph = GetDeviceCaps(dc, VERTRES as i32);
        let scale = (pw as f64 / w as f64).min(ph as f64 / h as f64);
        let (dw, dh) = ((w as f64 * scale) as i32, (h as f64 * scale) as i32);
        let result = if dw < 1 || dh < 1 || StartDocW(dc, &doc) <= 0 {
            false
        } else if StartPage(dc) > 0
            && StretchDIBits(
                dc,
                (pw - dw) / 2,
                (ph - dh) / 2,
                dw,
                dh,
                0,
                0,
                w,
                h,
                pixels.as_bytes().as_ptr().cast(),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            ) > 0
            && EndPage(dc) > 0
        {
            EndDoc(dc) > 0
        } else {
            AbortDoc(dc);
            false
        };
        DeleteDC(dc);
        result
    };
    if printed {
        Ok(())
    } else {
        Err("Ошибка передачи страницы принтеру.".into())
    }
}
