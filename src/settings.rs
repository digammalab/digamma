//! Bounded, versioned preferences. Two alternating snapshots preserve the last
//! committed record across a failed write; no PDF content or paths are stored.
use serde_json::{Value, json};
use std::path::PathBuf;

const MAX_BYTES: u64 = 16 * 1024;
const FILES: [&str; 2] = ["settings.json", "settings.backup.json"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    pub zoom: u8,
    pub percent: u16,
    pub navigation_open: bool,
    pub outline: bool,
    pub inspector_open: bool,
    pub comments: bool,
}
impl Default for View {
    fn default() -> Self {
        Self {
            zoom: 0,
            percent: 100,
            navigation_open: true,
            outline: false,
            inspector_open: false,
            comments: false,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preferences {
    pub dark: bool,
    pub accent: u8,
    pub tab_size: u8,
    pub md_read_font: String,
    pub md_read_size: u8,
    pub md_edit_font: String,
    pub md_edit_size: u8,
    pub md_text_color: u8,
    pub md_recover_drafts: bool,
    pub remember_window: bool,
    pub placement: Option<Placement>,
    pub maximized: bool,
    pub view: View,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            dark: false,
            accent: 0,
            tab_size: 2,
            md_read_font: String::new(),
            md_read_size: 16,
            md_edit_font: String::new(),
            md_edit_size: 16,
            md_text_color: 0,
            md_recover_drafts: false,
            remember_window: true,
            placement: None,
            maximized: false,
            view: View::default(),
        }
    }
}
impl Preferences {
    pub fn valid(&self) -> bool {
        self.accent < 4
            && self.md_text_color < 4
            && self.tab_size < 5
            && (12..=32).contains(&self.md_edit_size)
            && (12..=32).contains(&self.md_read_size)
            && [&self.md_read_font, &self.md_edit_font]
                .iter()
                .all(|s| s.len() <= 256 && !s.chars().any(char::is_control))
            && self.view.zoom <= 2
            && (50..=200).contains(&self.view.percent)
            && self.placement.is_none_or(|p| {
                (640..=10000).contains(&p.width)
                    && (400..=10000).contains(&p.height)
                    && p.x.unsigned_abs() <= 1_000_000
                    && p.y.unsigned_abs() <= 1_000_000
            })
    }
}
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Invalid,
    FutureVersion,
    TooLarge,
    Busy,
    Sequence,
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl Error {
    pub fn message(&self) -> &'static str {
        match self {
            Self::FutureVersion => {
                "Настройки созданы более новой версией. Их запись приостановлена; используйте новую версию Digamma."
            }
            Self::TooLarge => {
                "Файл настроек слишком большой. Запись приостановлена, чтобы сохранить исходные данные."
            }
            Self::Busy => {
                "Настройки заняты другим экземпляром. Повторите сохранение через «Настройки»."
            }
            Self::Invalid | Self::Sequence => {
                "Настройки не прошли проверку. Параметры этого запуска сохранены в памяти."
            }
            Self::Io(e) => {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    "Нет доступа к папке настроек. Параметры этого запуска сохранены в памяти."
                } else {
                    "Не удалось записать настройки. Проверьте доступ к папке; параметры этого запуска сохранены в памяти."
                }
            }
        }
    }
}
fn integer(v: &Value) -> Result<u64, Error> {
    v.as_u64().ok_or(Error::Invalid)
}
fn boolean(v: &Value) -> Result<bool, Error> {
    v.as_bool().ok_or(Error::Invalid)
}
fn decode(bytes: &[u8]) -> Result<(u64, Preferences), Error> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    let v: Value = serde_json::from_slice(bytes).map_err(|_| Error::Invalid)?;
    if integer(&v["version"])? != 1 {
        return Err(Error::FutureVersion);
    }
    let sequence = integer(&v["sequence"])?;
    if sequence == 0 {
        return Err(Error::Sequence);
    }
    let p = &v["preferences"];
    let view = &p["view"];
    let placement = if p.get("placement").is_some_and(Value::is_null) {
        None
    } else {
        let w = &p["placement"];
        Some(Placement {
            width: integer(&w["width"])?
                .try_into()
                .map_err(|_| Error::Invalid)?,
            height: integer(&w["height"])?
                .try_into()
                .map_err(|_| Error::Invalid)?,
            x: w["x"]
                .as_i64()
                .and_then(|n| n.try_into().ok())
                .ok_or(Error::Invalid)?,
            y: w["y"]
                .as_i64()
                .and_then(|n| n.try_into().ok())
                .ok_or(Error::Invalid)?,
        })
    };
    let prefs = Preferences {
        // v1 files written before 0.0.5 contain neither field.
        dark: p.get("dark").map(boolean).transpose()?.unwrap_or(false),
        accent: p
            .get("accent")
            .map(integer)
            .transpose()?
            .unwrap_or(0)
            .try_into()
            .map_err(|_| Error::Invalid)?,
        md_recover_drafts: p
            .get("md_recover_drafts")
            .map(boolean)
            .transpose()?
            .unwrap_or(false),
        md_text_color: p
            .get("md_text_color")
            .map(integer)
            .transpose()?
            .unwrap_or(0)
            .try_into()
            .map_err(|_| Error::Invalid)?,
        md_read_size: p
            .get("md_read_size")
            .map(integer)
            .transpose()?
            .unwrap_or(16)
            .try_into()
            .map_err(|_| Error::Invalid)?,
        md_read_font: p
            .get("md_read_font")
            .map(|v| v.as_str().ok_or(Error::Invalid))
            .transpose()?
            .unwrap_or_default()
            .to_owned(),
        md_edit_size: p
            .get("md_edit_size")
            .map(integer)
            .transpose()?
            .unwrap_or(16)
            .try_into()
            .map_err(|_| Error::Invalid)?,
        md_edit_font: p
            .get("md_edit_font")
            .map(|v| v.as_str().ok_or(Error::Invalid))
            .transpose()?
            .unwrap_or_default()
            .to_owned(),
        tab_size: p
            .get("tab_size")
            .map(integer)
            .transpose()?
            .unwrap_or(2)
            .try_into()
            .map_err(|_| Error::Invalid)?,
        remember_window: boolean(&p["remember_window"])?,
        maximized: boolean(&p["maximized"])?,
        placement,
        view: View {
            zoom: integer(&view["zoom"])?
                .try_into()
                .map_err(|_| Error::Invalid)?,
            percent: integer(&view["percent"])?
                .try_into()
                .map_err(|_| Error::Invalid)?,
            navigation_open: boolean(&view["navigation_open"])?,
            outline: boolean(&view["outline"])?,
            inspector_open: boolean(&view["inspector_open"])?,
            comments: boolean(&view["comments"])?,
        },
    };
    if !prefs.valid() {
        return Err(Error::Invalid);
    }
    Ok((sequence, prefs))
}
fn encode(sequence: u64, p: &Preferences) -> Result<Vec<u8>, Error> {
    if sequence == 0 || !p.valid() {
        return Err(Error::Invalid);
    }
    let placement = p
        .placement
        .map(|w| json!({"width":w.width,"height":w.height,"x":w.x,"y":w.y}));
    let v = p.view;
    let bytes=serde_json::to_vec_pretty(&json!({"version":1,"sequence":sequence,"preferences":{
        "dark":p.dark,"accent":p.accent,"tab_size":p.tab_size,
        "md_read_size":p.md_read_size,"md_text_color":p.md_text_color,
        "md_recover_drafts":p.md_recover_drafts,
        "md_edit_size":p.md_edit_size,
        "md_read_font":p.md_read_font,"md_edit_font":p.md_edit_font,
        "remember_window":p.remember_window,"placement":placement,"maximized":p.maximized,
        "view":{"zoom":v.zoom,"percent":v.percent,"navigation_open":v.navigation_open,"outline":v.outline,"inspector_open":v.inspector_open,"comments":v.comments}
    }})).map_err(|_| Error::Invalid)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::Invalid);
    }
    Ok(bytes)
}
#[derive(Clone)]
pub struct Store {
    pub directory: PathBuf,
}
pub struct Loaded {
    pub preferences: Preferences,
    pub notice: &'static str,
    pub attention: bool,
    pub readonly: bool,
}
impl Store {
    pub fn system() -> Result<Self, Error> {
        let directory = if let Some(path) = std::env::var_os("PAPERFLOW_SETTINGS_DIR") {
            std::path::absolute(PathBuf::from(path))?
        } else if cfg!(windows) {
            PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or(Error::Invalid)?).join("Paperflow")
        } else if cfg!(target_os = "macos") {
            PathBuf::from(std::env::var_os("HOME").ok_or(Error::Invalid)?)
                .join("Library/Application Support/Paperflow")
        } else {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
                .ok_or(Error::Invalid)?
                .join("paperflow")
        };
        if !directory.is_absolute() {
            return Err(Error::Invalid);
        }
        Ok(Self { directory })
    }
    fn snapshots(&self) -> crate::snapshot_store::Store {
        crate::snapshot_store::Store {
            directory: self.directory.clone(),
            files: FILES,
            lock: "settings.lock",
            prefix: "settings",
            max_bytes: MAX_BYTES,
        }
    }
    fn slots(&self) -> crate::snapshot_store::Slots<Preferences> {
        self.snapshots().slots(decode)
    }
    pub fn load(&self) -> Loaded {
        let slots = self.slots();
        let readonly = slots
            .iter()
            .any(|s| matches!(s, Err(Error::FutureVersion | Error::TooLarge)));
        let best = slots
            .iter()
            .filter_map(|s| s.as_ref().ok()?.as_ref())
            .max_by_key(|r| r.0);
        let damaged = slots.iter().any(Result::is_err);
        Loaded {
            preferences: best.map(|r| r.1.clone()).unwrap_or_default(),
            readonly,
            attention: damaged,
            notice: if slots.iter().any(|s| matches!(s, Err(Error::TooLarge))) {
                "Файл настроек слишком большой. Его запись приостановлена; исходные данные сохранены."
            } else if readonly {
                "Найдены настройки более новой версии. Их запись приостановлена."
            } else if damaged && best.is_some() {
                "Настройки восстановлены из исправной копии."
            } else if damaged {
                "Настройки не удалось прочитать. Используются стандартные параметры."
            } else {
                "Настройки сохраняются на этом компьютере."
            },
        }
    }
    pub fn save(&self, preferences: &Preferences) -> Result<(), Error> {
        if !preferences.valid() {
            return Err(Error::Invalid);
        }
        self.snapshots().save(preferences, decode, encode)
    }
}
