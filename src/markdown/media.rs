//! Local attachments. Loading a note must never fetch remote images.
use super::*;
use crate::local_image::{MAX_FILE, MAX_PIXELS, bytes, decode};
use crate::{NotePhoto, PhotoView};
use std::collections::VecDeque;
use std::time::SystemTime;

const EXT: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "gif"];

pub(super) fn item(dest: &str, raw: &str, title: &str) -> NotePhoto {
    let width = raw
        .strip_prefix("![[")
        .and_then(|s| s.strip_suffix("]]"))
        .and_then(|s| s.rsplit_once('|'))
        .and_then(|(_, w)| w.trim().parse::<i32>().ok())
        .unwrap_or(0);
    let wiki = raw.starts_with("![[");
    let alt = if wiki {
        ""
    } else {
        raw.strip_prefix("![")
            .and_then(|v| v.rsplit_once("]("))
            .map_or("", |v| v.0)
    };
    NotePhoto {
        src: dest.into(),
        width: width.clamp(0, 4096),
        alt: alt
            .replace("\\[", "[")
            .replace("\\]", "]")
            .replace("\\\\", "\\")
            .into(),
        caption: title.into(),
        wiki,
        syntax: raw.into(),
        start: -1,
    }
}

// Display text may have a rewritten bullet, stripped quotes or escaped table
// pipes. Bind each tile to its occurrence in the untouched source cell.
pub(super) fn bind_photos(cell: &mut NoteCell) {
    if cell.photos.row_count() == 0 {
        return;
    }
    use pulldown_cmark::{Event, Options, Parser, Tag};
    let mut spans = Parser::new_ext(&cell.raw, Options::ENABLE_WIKILINKS)
        .into_offset_iter()
        .filter_map(|(e, range)| matches!(e, Event::Start(Tag::Image { .. })).then_some(range));
    for (i, mut photo) in cell.photos.iter().enumerate() {
        let Some(range) = spans.find(|r| &cell.raw[r.clone()] == photo.syntax.as_str()) else {
            continue;
        };
        photo.start = range.start as i32;
        cell.photos.set_row_data(i, photo);
    }
}

fn replace_photo(
    n: &mut State,
    (row, col): (i32, i32),
    photo: &NotePhoto,
    path: &str,
    alt: &str,
    caption: &str,
    convert: bool,
) -> io::Result<()> {
    let stale = || io::Error::other("Строка изменилась. Выберите рисунок повторно.");
    if !n.view.editing || n.view.source || photo.start < 0 {
        return Err(stale());
    }
    let block = n.view.blocks.row_data(row as usize).ok_or_else(stale)?;
    let cell = block.cells.row_data(col as usize).ok_or_else(stale)?;
    let start = photo.start as usize;
    let end = start + photo.syntax.len();
    if cell.raw.get(start..end) != Some(photo.syntax.as_str())
        || !cell.photos.iter().any(|p| &p == photo)
    {
        return Err(stale());
    }
    if path.trim().is_empty()
        || [path, alt, caption]
            .iter()
            .any(|v| v.contains(['\n', '\r', '\0']))
    {
        return Err(io::Error::other(
            "Укажите локальный путь и однострочные подписи",
        ));
    }
    let src = path.trim().replace('\\', "/");
    if !convert
        && src == photo.src.as_str()
        && alt == photo.alt.as_str()
        && caption == photo.caption.as_str()
    {
        return Ok(());
    }
    if src != photo.src.as_str() {
        let base = n
            .file
            .path
            .as_deref()
            .ok_or_else(|| io::Error::other("Сначала сохраните заметку"))?;
        let candidate = resolve(base, &src)?;
        decode(&bytes(&candidate)?)?;
    }
    let escape_path = |s: &str| {
        s.replace(' ', "%20")
            .replace('(', "%28")
            .replace(')', "%29")
            .replace('<', "%3C")
            .replace('>', "%3E")
            .replace('"', "%22")
            .replace('[', "%5B")
            .replace(']', "%5D")
    };
    let replacement = if photo.wiki && !convert {
        if !alt.is_empty() || !caption.is_empty() || src.contains(['|', ']']) {
            return Err(io::Error::other(
                "Для подписи выберите преобразование в Markdown",
            ));
        }
        let suffix = photo
            .syntax
            .strip_suffix("]]")
            .and_then(|s| s.split_once('|'))
            .map_or_else(String::new, |(_, w)| format!("|{w}"));
        format!("![[{src}{suffix}]]")
    } else {
        let alt = if !photo.wiki && alt == photo.alt.as_str() {
            photo
                .syntax
                .strip_prefix("![")
                .and_then(|s| s.rsplit_once("]("))
                .map(|p| p.0.to_owned())
                .ok_or_else(stale)?
        } else {
            alt.replace('\\', "\\\\")
                .replace('[', "\\[")
                .replace(']', "\\]")
        };
        let title = if caption.is_empty() {
            String::new()
        } else {
            format!(
                " \"{}\"",
                caption.replace('\\', "\\\\").replace('"', "\\\"")
            )
        };
        format!("![{alt}]({}{title})", escape_path(&src))
    };
    if block.table && replacement.contains('|') {
        return Err(io::Error::other(
            "В таблице исправьте разделители в режиме «Исходник»",
        ));
    }
    let base = n.starts[row as usize] + cell.start as usize;
    if n.text.get(base + start..base + end) != Some(photo.syntax.as_str()) {
        return Err(stale());
    }
    n.splice(base + start..base + end, &replacement);
    n.focus(row, col, (start + replacement.len()) as i32);
    Ok(())
}

struct Cached {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    frames: Rc<VecModel<PhotoView>>,
}
thread_local! {
    static CACHE:RefCell<VecDeque<Cached>>=const{RefCell::new(VecDeque::new())};
}

fn resolve(base: &Path, src: &str) -> io::Result<PathBuf> {
    resolve_in(base, src, folder::configured(base).as_deref())
}

pub(super) fn resolve_in(base: &Path, src: &str, chosen: Option<&Path>) -> io::Result<PathBuf> {
    let s = links::decoded(src)?.replace('\\', "/");
    if s.contains([':', '\0']) || s.starts_with('/') || s.is_empty() {
        return Err(io::Error::other(
            "Доступны только локальные относительные пути",
        ));
    }
    let root = folder::scope(base, chosen);
    let mut path = base
        .parent()
        .ok_or_else(|| io::Error::other("Сначала сохраните заметку"))?
        .to_owned();
    for piece in s.split('/') {
        match piece {
            "" | "." => continue,
            ".." if path != root => {
                path.pop();
            }
            ".." => return Err(io::Error::other("Изображение вне папки заметок")),
            name => {
                path.push(name);
                if std::fs::symlink_metadata(&path)?.file_type().is_symlink() {
                    return Err(io::Error::other("Ссылки на внешние файлы отключены"));
                }
            }
        }
    }
    let path = path.canonicalize()?;
    if !path.starts_with(&root) {
        return Err(io::Error::other("Изображение вне папки заметок"));
    }
    Ok(path)
}

// A single decoder bounds peak allocations. Only the affected image row changes
// when decoding completes, so large notes never need a second Markdown parse.
type Pixels = slint::SharedPixelBuffer<slint::Rgba8Pixel>;
type Job = (PathBuf, std::sync::mpsc::Sender<io::Result<Pixels>>);

pub(super) fn raster(path: &Path) -> io::Result<Pixels> {
    if path.canonicalize()? != path {
        return Err(io::Error::other("Путь к изображению изменился"));
    }
    let (pic, _) = decode(&bytes(path)?)?;
    let pic = if pic.width().max(pic.height()) > 2400 {
        pic.thumbnail(2400, 2400)
    } else {
        pic
    }
    .into_rgba8();
    Ok(Pixels::clone_from_slice(
        pic.as_raw(),
        pic.width(),
        pic.height(),
    ))
}

fn prune(cache: &mut VecDeque<Cached>) {
    let mut total: u64 = cache
        .iter()
        .filter_map(|c| c.frames.row_data(0))
        .map(|view| {
            let size = view.picture.size();
            size.width as u64 * size.height as u64
        })
        .sum();
    while cache.len() > 24 || total > 12_000_000 {
        let Some(old) = cache.pop_front() else { break };
        if let Some(view) = old.frames.row_data(0) {
            let size = view.picture.size();
            total -= size.width as u64 * size.height as u64;
        }
    }
}

fn receive(
    frames: std::rc::Weak<VecModel<PhotoView>>,
    rx: std::sync::mpsc::Receiver<io::Result<Pixels>>,
) {
    use std::sync::mpsc::TryRecvError;
    slint::Timer::single_shot(Duration::from_millis(16), move || {
        let Some(model) = frames.upgrade() else {
            return;
        };
        let result = match rx.try_recv() {
            Err(TryRecvError::Empty) => return receive(frames, rx),
            Err(TryRecvError::Disconnected) => Err(io::Error::other("Декодер недоступен")),
            Ok(value) => value,
        };
        let row = match result {
            Ok(pixels) => PhotoView {
                picture: slint::Image::from_rgba8(pixels),
                ..Default::default()
            },
            Err(e) => PhotoView {
                error: e.to_string().into(),
                ..Default::default()
            },
        };
        model.set_row_data(0, row);
        CACHE.with_borrow_mut(prune);
    });
}

fn load(
    base: &str,
    src: &str,
    tx: &std::sync::mpsc::SyncSender<Job>,
) -> io::Result<ModelRc<PhotoView>> {
    let path = resolve(Path::new(base), src)?;
    let meta = path.metadata()?;
    let modified = meta.modified().ok();
    CACHE.with_borrow_mut(|cache| {
        if let Some(i) = cache
            .iter()
            .position(|c| c.path == path && c.modified == modified && c.size == meta.len())
        {
            let hit = cache.remove(i).unwrap();
            let frames = hit.frames.clone();
            cache.push_back(hit);
            return Ok(frames.into());
        }
        let frames = Rc::new(VecModel::from(vec![PhotoView {
            error: "Загрузка изображения…".into(),
            ..Default::default()
        }]));
        let (reply, rx) = std::sync::mpsc::channel();
        tx.try_send((path.clone(), reply))
            .map_err(|_| io::Error::other("Очередь изображений занята"))?;
        receive(Rc::downgrade(&frames), rx);
        cache.push_back(Cached {
            path,
            modified,
            size: meta.len(),
            frames: frames.clone(),
        });
        prune(cache);
        Ok(frames.into())
    })
}

fn attach(note: &Path, data: &[u8]) -> io::Result<String> {
    if data.len() as u64 > MAX_FILE {
        return Err(io::Error::other("Изображение больше 32 МиБ"));
    }
    let (_, format) = decode(data)?;
    let ext = format.extensions_str()[0];
    let dir = note
        .parent()
        .ok_or_else(|| io::Error::other("Нет папки заметки"))?
        .join("assets");
    if !dir.exists() {
        std::fs::create_dir(&dir)?;
    }
    if dir.symlink_metadata()?.file_type().is_symlink() || dir.canonicalize()? != dir {
        return Err(io::Error::other("Проверьте папку assets рядом с заметкой"));
    }
    let mut file = tempfile::Builder::new()
        .prefix("image-")
        .suffix(&format!(".{ext}"))
        .tempfile_in(&dir)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    let (_, path) = file.keep().map_err(|e| e.error)?;
    Ok(format!(
        "![Изображение](assets/{})",
        path.file_name().unwrap().to_string_lossy()
    ))
}

fn clipboard_png(pic: arboard::ImageData<'_>) -> io::Result<Vec<u8>> {
    if pic.width.saturating_mul(pic.height) > MAX_PIXELS as usize {
        return Err(io::Error::other("Слишком большое изображение"));
    }
    let mut png = Vec::new();
    use image::ImageEncoder;
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            &pic.bytes,
            pic.width as u32,
            pic.height as u32,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(io::Error::other)?;
    Ok(png)
}

// Both the file picker and clipboard feed the same edit, including its undo boundary.
fn insert_photo(n: &mut State, data: &[u8], a: i32, p: i32) -> io::Result<()> {
    let Some(base) = &n.file.path else {
        return Ok(());
    };
    let (r, c) = (n.view.row, n.view.col);
    let block = n.view.blocks.row_data(r as usize).unwrap();
    let cell = block.cells.row_data(c as usize).unwrap();
    let text = attach(base, data)?;
    let bound = |i: i32| {
        cell.raw
            .floor_char_boundary((i.max(0) as usize).min(cell.raw.len()))
    };
    let (lo, hi) = (bound(a.min(p)), bound(a.max(p)));
    let mut line = cell.raw.to_string();
    line.replace_range(lo..hi, &text);
    let end = (lo + text.len()) as i32;
    n.dismiss();
    n.action("edit", r, c, &line, end, end);
    n.focus(r, c, end);
    n.view.status = "Вложение в assets · Ctrl+S сохраняет заметку".into();
    Ok(())
}

pub(super) fn setup(ui: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    ui.on_md_pick_photo(|base| {
        let base = Path::new(base.as_str());
        let Some(dir) = base.parent() else {
            return Default::default();
        };
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Изображения", EXT)
            .set_directory(folder::display(dir))
            .pick_file()
        else {
            return Default::default();
        };
        path.canonicalize()
            .ok()
            .and_then(|path| folder::relative(base, &path))
            .map(|path| {
                path.to_string_lossy()
                    .replace('\\', "/")
                    .replace('%', "%25")
                    .into()
            })
            .unwrap_or_else(|| path.to_string_lossy().as_ref().into())
    });
    let weak = ui.as_weak();
    let state = tabs.clone();
    ui.on_md_replace_photo(move |token, row, col, photo, path, alt, caption, convert| {
        let Some(ui) = weak.upgrade() else {
            return "Окно закрыто".into();
        };
        let mut tabs = state.borrow_mut();
        let Some(n) = tabs
            .shown_note_mut()
            .and_then(|s| s.markdown.as_mut())
            .filter(|n| n.view.token == token)
        else {
            return "Заметка изменилась".into();
        };
        if let Err(e) = replace_photo(n, (row, col), &photo, &path, &alt, &caption, convert) {
            return e.to_string().into();
        }
        n.sync(&ui);
        crate::show_tab_strip(&ui, &tabs);
        Default::default()
    });
    let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(64);
    let _ = std::thread::Builder::new()
        .name("note-images".into())
        .spawn(move || {
            for (path, reply) in rx {
                let _ = reply.send(raster(&path));
            }
        });
    ui.on_md_load_photo(move |base, src| {
        load(&base, &src, &tx).unwrap_or_else(|e| {
            ModelRc::new(VecModel::from(vec![PhotoView {
                error: format!("{src} · {e}").into(),
                ..Default::default()
            }]))
        })
    });
    let weak = ui.as_weak();
    let tabs = tabs.clone();
    ui.on_md_insert_photo(move |token, paste, a, p| {
        let Some(ui) = weak.upgrade() else {
            return false;
        };
        if ui.get_md_token() != token {
            return false;
        }
        let data = if paste {
            let Ok(mut clip) = arboard::Clipboard::new() else {
                return false;
            };
            if clip.get_text().is_ok_and(|s| !s.is_empty()) {
                return false;
            }
            let Ok(pic) = clip.get_image() else {
                return false;
            };
            clipboard_png(pic)
        } else {
            let mut dialog = rfd::FileDialog::new().add_filter("Изображения", EXT);
            if let Some(dir) = tabs
                .borrow()
                .shown_note()
                .and_then(|s| s.markdown.as_ref())
                .and_then(|n| n.file.path.as_deref())
                .and_then(Path::parent)
            {
                dialog = dialog.set_directory(folder::display(dir));
            }
            let Some(path) = dialog.pick_file() else {
                return true;
            };
            bytes(&path)
        };
        let result = (|| -> io::Result<()> {
            let data = data?;
            let unsaved = tabs
                .borrow()
                .shown_note()
                .and_then(|s| s.markdown.as_ref())
                .is_some_and(|n| n.untitled());
            if unsaved {
                save(&ui, &tabs, false)?;
            }
            let mut st = tabs.borrow_mut();
            let Some(n) = st.shown_note_mut().and_then(|s| s.markdown.as_mut()) else {
                return Ok(());
            };
            if n.view.token != token || !n.view.editing || n.view.source || n.view.marked {
                return Ok(());
            }
            insert_photo(n, &data, a, p)?;
            n.sync(&ui);
            crate::show_tab_strip(&ui, &st);
            Ok(())
        })();
        if let Err(e) = result {
            error(e)
        }
        true
    });
}
