//! Profile-only DjVu annotations. Coordinates are normalized against the page raster.
use super::{AppWindow, COLORS, DocumentFormat, DocumentSession, Mark, PageSize, TabManager};
use serde::{Deserialize, Serialize};
use slint::{Color, ComponentHandle, ModelRc};
use std::{
    cell::RefCell,
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
};

const LIMIT: u64 = 4 * 1024 * 1024;
type Result<T> = std::result::Result<T, &'static str>;
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Note {
    page: u32,
    rgb: [u8; 3],
    point: (f32, f32),
    boxes: Vec<[f32; 4]>,
    author: String,
    text: String,
}
impl Note {
    fn anchor(&self) -> [f32; 4] {
        self.boxes.first().copied().unwrap_or([
            (self.point.0 - 0.01).clamp(0., 0.98),
            (self.point.1 - 0.008).clamp(0., 0.984),
            0.02,
            0.016,
        ])
    }
    fn valid(&self, count: usize) -> bool {
        let unit = |v: f32| (0.0..=1.0).contains(&v);
        self.page > 0
            && self.page as usize <= count
            && unit(self.point.0)
            && unit(self.point.1)
            && self.boxes.len() <= 256
            && self.author.len() <= 1024
            && self.text.len() <= 65536
            && self.boxes.iter().all(|&[x, y, w, h]| {
                unit(x) && unit(y) && w > 0.0 && h > 0.0 && x + w <= 1.001 && y + h <= 1.001
            })
    }
    fn row(&self) -> crate::DjNote {
        let [r, g, b] = self.rgb;
        let mut boxes = self.boxes.clone();
        if boxes.is_empty() {
            boxes.push(self.anchor());
        }
        crate::DjNote {
            page: self.page as i32 - 1,
            shade: Color::from_rgb_u8(r, g, b),
            pin: self.boxes.is_empty(),
            author: crate::review_authors::display_name(&self.author).into(),
            body: if self.text.is_empty() {
                "Подсветка".into()
            } else {
                self.text.as_str().into()
            },
            boxes: ModelRc::from(
                boxes
                    .into_iter()
                    .map(|[x, y, width, height]| crate::SelectionRect {
                        x,
                        y,
                        width,
                        height,
                    })
                    .collect::<Vec<_>>()
                    .as_slice(),
            ),
        }
    }
}

fn location(path: &Path) -> Result<PathBuf> {
    let root = crate::settings::Store::system()
        .map_err(|_| "Нет доступа к профилю.")?
        .directory
        .join("djvu-notes-v1");
    crate::doc_identity::profile_file(path, &root).map_err(|_| "Не удалось проверить файл DjVu.")
}
fn read(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(f) => {
            f.take(LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "Ошибка чтения пометок.")?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(b"[]".to_vec()),
        Err(_) => return Err("Нет доступа к пометкам."),
    }
    if bytes.len() as u64 > LIMIT {
        return Err("Пометки превышают 4 МиБ.");
    }
    Ok(bytes)
}
#[derive(Default)]
pub(super) struct Local {
    path: Option<PathBuf>,
    baseline: [u8; 32],
    notes: Vec<Note>,
    selected: Option<usize>,
    error: Option<&'static str>,
    pub(super) edit: Option<usize>,
    pub(super) delete: Option<usize>,
}
impl Local {
    fn load(&mut self, doc: &Path, count: usize) -> Result<()> {
        let path = location(doc)?;
        let bytes = read(&path)?;
        let notes: Vec<Note> = serde_json::from_slice(&bytes)
            .map_err(|_| "Файл пометок повреждён или создан другой версией.")?;
        if notes.len() > 2048 || !notes.iter().all(|n| n.valid(count)) {
            return Err("Некорректные пометки. Запись отключена.");
        }
        self.baseline = paperflow_edit::digest(&bytes);
        self.notes = notes;
        self.path = Some(path);
        Ok(())
    }
    fn commit(&mut self, doc: &Path, notes: Vec<Note>) -> Result<()> {
        let path = self.path.as_ref().ok_or("Пометки недоступны.")?;
        if location(doc)? != *path {
            return Err("Книга изменилась. Откройте её заново.");
        }
        let data = serde_json::to_vec(&notes).map_err(|_| "Ошибка кодирования пометок.")?;
        if notes.len() > 2048 || data.len() as u64 > LIMIT {
            return Err("Лимит на книгу — 2048 пометок или 4 МиБ.");
        }
        let dir = path.parent().ok_or("Нет папки профиля.")?;
        let err = |_| "Не удалось записать пометки в профиль.";
        fs::create_dir_all(dir).map_err(err)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))
            .map_err(err)?;
        lock.try_lock().map_err(|_| "Пометки уже сохраняются.")?;
        if paperflow_edit::digest(&read(path)?) != self.baseline {
            return Err("Пометки изменились. Откройте книгу заново.");
        }
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(err)?;
        file.write_all(&data).map_err(err)?;
        file.as_file().sync_all().map_err(err)?;
        file.persist(path)
            .map_err(|_| "Запись пометок заблокирована.")?;
        self.baseline = paperflow_edit::digest(&data);
        self.notes = notes;
        Ok(())
    }
    pub(super) fn save(&mut self, doc: &Path, count: usize, m: &Mark) -> Result<()> {
        let note = Note {
            page: m.page,
            author: m.author.clone(),
            text: m.contents.clone(),
            rgb: m.rgb,
            point: m.point,
            boxes: m
                .rects
                .iter()
                .map(|r| [r.x, r.y, r.width, r.height])
                .collect(),
        };
        if !note.valid(count) {
            return Err("Проверьте длину текста и границы выделения.");
        }
        let mut notes = self.notes.clone();
        if let Some(i) = self.edit {
            *notes.get_mut(i).ok_or("Пометка не найдена.")? = note;
        } else {
            notes.push(note);
        }
        self.commit(doc, notes)?;
        self.selected = self.edit.or_else(|| self.notes.len().checked_sub(1));
        self.edit = None;
        Ok(())
    }
    pub(super) fn select(&mut self, ui: &AppWindow, page: usize, index: usize) -> bool {
        if self
            .notes
            .get(index)
            .is_none_or(|n| n.page as usize != page + 1)
        {
            return false;
        }
        self.selected = Some(index);
        ui.set_dj_selected(index as i32);
        ui.invoke_reveal_dj_note();
        true
    }
    pub(super) fn show(&self, ui: &AppWindow) {
        ui.set_dj_selected(self.selected.map_or(-1, |i| i as i32));
        ui.set_dj_status(
            self.error
                .unwrap_or("Хранятся на этом устройстве. Добавить через правый клик на странице.")
                .into(),
        );
        ui.set_dj_notes(ModelRc::from(
            self.notes
                .iter()
                .map(Note::row)
                .collect::<Vec<_>>()
                .as_slice(),
        ));
    }
    pub(super) fn remove(&mut self, ui: &AppWindow, doc: &Path, index: usize) {
        if index >= self.notes.len() {
            return;
        }
        let mut notes = self.notes.clone();
        notes.remove(index);
        match self.commit(doc, notes) {
            Ok(()) => {
                self.selected = self
                    .selected
                    .filter(|&i| i != index)
                    .map(|i| i - usize::from(i > index));
                self.show(ui);
            }
            Err(e) => ui.set_dj_status(e.into()),
        }
    }
}
pub(super) fn poll(ui: &AppWindow, s: &mut DocumentSession) {
    if s.format != Some(DocumentFormat::Djvu) || s.count == 0 {
        return;
    }
    let local = &mut s.context.local;
    if local.path.is_none() && local.error.is_none() {
        local.error = local.load(&s.resolved_path, s.count).err();
        local.show(ui);
    }
}
pub(super) fn install(window: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = window.as_weak();
    let tabs = Rc::clone(tabs);
    window.on_dj_action(move|index,action|{
        let Some(ui)=weak.upgrade() else{return};
        let mut tabs=tabs.borrow_mut();
        let Some(s)=tabs.active_mut() else{return};
        if s.format!=Some(DocumentFormat::Djvu){return;}
        let Some(key)=s.key() else{return};
        let i=index as usize;
        let Some(n)=s.context.local.notes.get(i) else{return};
        match action {
            0=>{
                let page = n.page as usize - 1;
                let [x,y,w,h] = n.anchor();
                if page + 1 != s.current_page {
                    crate::navigation::record(s,&ui);
                }
                s.jump_to=Some(page);
                s.jump_rect=crate::document_reader::TextRect::clipped(x,y,w,h);
                s.context.local.select(&ui,page,i);
            }
            1=>{
                s.context.author=n.author.clone();
                s.context.color=COLORS.iter().position(|c|c==&n.rgb).unwrap_or_default();
                s.context.by_author=false;
                s.context.keep_color=false;
                s.context.problem.clear();
                s.context.local.edit=Some(i);
                s.context.compose=Some((key,Mark{style:Default::default(),reply_to:None,page:n.page,
                  rects:n.boxes.iter().map(|&[x,y,width,height]|paperflow_edit::annotation::Rect{x,y,width,height}).collect(),
                  point:n.point,author:n.author.clone(),contents:n.text.clone(),rgb:n.rgb},PageSize{width:1.,height:1.}));
                super::show(&ui,s);ui.invoke_focus_note();
            }
            2=>{
                s.context.local.delete=Some(i);
                ui.set_delete_note_text(format!("Удалить локальную пометку на странице {}? Это действие нельзя отменить.\n{}",n.page,n.text.chars().take(200).collect::<String>()).into());
                ui.set_delete_note_open(true);ui.invoke_focus_delete_cancel();
            }
            _=>{}
        }
    });
}
