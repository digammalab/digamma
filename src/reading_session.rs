//! Reading bookmarks only: no PDF bytes, editor state, history, or search text.
use crate::{
    document_session::DocumentSession,
    settings::{Error, View},
    snapshot_store,
};
use serde_json::{Value, json};
use std::path::PathBuf;
pub const MAX_TABS: usize = 32;
const MAX_BYTES: u64 = 256 * 1024;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Anchor {
    pub page: u32,
    pub vertical: u16,
    pub horizontal: u16,
}
impl Anchor {
    pub fn capture(s: &DocumentSession) -> Self {
        if let Some(pending) = s.reading_restore {
            return pending;
        }
        let index = s
            .layout
            .visible(s.scroll_top, 1.0)
            .start
            .min(s.layout.pages.len().saturating_sub(1));
        let vertical = s.layout.pages.get(index).map_or(0.0, |p| {
            ((s.scroll_top - p.y) / p.height.max(1.0)).clamp(0.0, 1.0)
        });
        let overflow = s
            .layout_key
            .map_or(0.0, |(width, ..)| (s.layout.width - width).max(0.0));
        let horizontal = if overflow > 0.0 {
            (-s.scroll_x / overflow).clamp(0.0, 1.0)
        } else {
            0.5
        };
        Self {
            page: index as u32,
            vertical: (vertical * 10000.0).round() as u16,
            horizontal: (horizontal * 10000.0).round() as u16,
        }
    }
    pub fn position(
        self,
        layout: &crate::page_layout::PageLayout,
        width: f32,
    ) -> Option<(usize, f32, f32)> {
        let index = (self.page as usize).min(layout.pages.len().checked_sub(1)?);
        let p = &layout.pages[index];
        Some((
            index,
            p.y + p.height * f32::from(self.vertical) / 10000.0,
            -(layout.width - width).max(0.0) * f32::from(self.horizontal) / 10000.0,
        ))
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bookmark {
    pub path: String,
    pub anchor: Anchor,
    pub view: View,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub enabled: bool,
    pub tabs: Vec<Bookmark>,
    pub active: Option<usize>,
}
impl Default for Session {
    fn default() -> Self {
        Self {
            enabled: true,
            tabs: Vec::new(),
            active: None,
        }
    }
}
fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.contains('\0')
        && PathBuf::from(path).is_absolute()
        && crate::is_document_path(std::path::Path::new(path))
}
impl Session {
    fn valid(&self) -> bool {
        self.tabs.len() <= MAX_TABS
            && (if self.tabs.is_empty() {
                self.active.is_none()
            } else {
                self.active.is_some_and(|i| i < self.tabs.len())
            })
            && self.tabs.iter().all(|b| {
                valid_path(&b.path)
                    && b.anchor.page <= 1_000_000
                    && b.anchor.vertical <= 10000
                    && b.anchor.horizontal <= 10000
                    && b.view.zoom <= 2
                    && (50..=200).contains(&b.view.percent)
            })
    }
    pub fn capture(tabs: &crate::tab_manager::TabManager, enabled: bool) -> (Self, usize) {
        let mut result = Self {
            enabled,
            ..Self::default()
        };
        if !enabled {
            return (result, 0);
        }
        let mut omitted = 0;
        let active = tabs.active_index();
        let count = tabs.len();
        for index in 0..count {
            // Keep the active tab even when it lies beyond the first 32 slots.
            if count > MAX_TABS
                && index >= MAX_TABS - usize::from(active.is_some_and(|i| i >= MAX_TABS))
                && Some(index) != active
            {
                omitted += 1;
                continue;
            }
            let s = tabs.session_at(index).unwrap();
            if s.markdown.as_ref().is_some_and(|n| n.untitled()) {
                continue;
            }
            let Some(path) = s.resolved_path.to_str().filter(|p| valid_path(p)) else {
                omitted += 1;
                continue;
            };
            if result.tabs.iter().any(|b| b.path == path) {
                omitted += 1;
                continue;
            }
            if Some(index) == active {
                result.active = Some(result.tabs.len());
            }
            result.tabs.push(Bookmark {
                path: path.to_owned(),
                anchor: Anchor::capture(s),
                view: View::capture(s),
            });
        }
        if result.active.is_none() && !result.tabs.is_empty() {
            result.active = Some(0);
        }
        (result, omitted)
    }
}
fn decode(bytes: &[u8]) -> Result<(u64, Session), Error> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    let v: Value = serde_json::from_slice(bytes).map_err(|_| Error::Invalid)?;
    if v["version"].as_u64().ok_or(Error::Invalid)? != 1 {
        return Err(Error::FutureVersion);
    }
    let seq = v["sequence"]
        .as_u64()
        .filter(|s| *s > 0)
        .ok_or(Error::Invalid)?;
    let enabled = v["enabled"].as_bool().ok_or(Error::Invalid)?;
    let rows = v["tabs"]
        .as_array()
        .filter(|t| t.len() <= MAX_TABS)
        .ok_or(Error::Invalid)?;
    let active = if v.get("active").is_some_and(Value::is_null) {
        None
    } else {
        Some(
            usize::try_from(v["active"].as_u64().ok_or(Error::Invalid)?)
                .map_err(|_| Error::Invalid)?,
        )
    };
    let mut tabs = Vec::new();
    for r in rows {
        let number = |key: &str| r[key].as_u64().ok_or(Error::Invalid);
        let view = &r["view"];
        let int = |key: &str| view[key].as_u64().ok_or(Error::Invalid);
        let flag = |key: &str| view[key].as_bool().ok_or(Error::Invalid);
        let b = Bookmark {
            path: r["path"].as_str().ok_or(Error::Invalid)?.to_owned(),
            anchor: Anchor {
                page: number("page")?.try_into().map_err(|_| Error::Invalid)?,
                vertical: number("vertical")?.try_into().map_err(|_| Error::Invalid)?,
                horizontal: number("horizontal")?
                    .try_into()
                    .map_err(|_| Error::Invalid)?,
            },
            view: View {
                zoom: int("zoom")?.try_into().map_err(|_| Error::Invalid)?,
                percent: int("percent")?.try_into().map_err(|_| Error::Invalid)?,
                navigation_open: flag("navigation_open")?,
                outline: flag("outline")?,
                inspector_open: flag("inspector_open")?,
                comments: flag("comments")?,
            },
        };
        if tabs.iter().any(|old: &Bookmark| old.path == b.path) {
            return Err(Error::Invalid);
        }
        tabs.push(b);
    }
    let session = Session {
        enabled,
        tabs,
        active,
    };
    if !session.valid() {
        return Err(Error::Invalid);
    }
    Ok((seq, session))
}
fn encode(seq: u64, s: &Session) -> Result<Vec<u8>, Error> {
    if seq == 0 || !s.valid() {
        return Err(Error::Invalid);
    }
    serde_json::to_vec_pretty(&json!({"version":1,"sequence":seq,"enabled":s.enabled,"active":s.active,"tabs":s.tabs.iter().map(|b|{
        let a=b.anchor;let v=b.view;
        json!({"path":b.path,"page":a.page,"vertical":a.vertical,"horizontal":a.horizontal,"view":{"zoom":v.zoom,"percent":v.percent,"navigation_open":v.navigation_open,"outline":v.outline,"inspector_open":v.inspector_open,"comments":v.comments}})
    }).collect::<Vec<_>>()})).map_err(|_|Error::Invalid)
}
#[derive(Clone)]
pub struct Store {
    pub directory: PathBuf,
}
pub struct Loaded {
    pub session: Session,
    pub readonly: bool,
    pub attention: bool,
    pub notice: &'static str,
}
impl Store {
    pub fn system() -> Result<Self, Error> {
        Ok(Self {
            directory: crate::settings::Store::system()?.directory,
        })
    }
    fn snapshots(&self) -> snapshot_store::Store {
        snapshot_store::Store {
            directory: self.directory.clone(),
            files: ["reading-session.json", "reading-session.backup.json"],
            lock: "reading-session.lock",
            prefix: "reading-session",
            max_bytes: MAX_BYTES,
        }
    }
    pub fn load(&self) -> Loaded {
        let slots = self.snapshots().slots(decode);
        let readonly = slots
            .iter()
            .any(|s| matches!(s, Err(Error::FutureVersion | Error::TooLarge)));
        let best = slots
            .iter()
            .filter_map(|s| s.as_ref().ok()?.as_ref())
            .max_by_key(|r| r.0);
        let damaged = slots.iter().any(Result::is_err);
        Loaded {
            session: best.map(|r| r.1.clone()).unwrap_or_default(),
            readonly,
            attention: damaged,
            notice: if readonly {
                "Сеанс чтения: версия или размер файла не поддерживаются; запись приостановлена."
            } else if damaged && best.is_some() {
                "Сеанс чтения восстановлен из исправной копии."
            } else if damaged {
                "Сеанс чтения повреждён; используются пустые вкладки."
            } else {
                "Сеанс чтения сохраняется на этом компьютере."
            },
        }
    }
    pub fn save(&self, s: &Session) -> Result<(), Error> {
        if !s.valid() {
            return Err(Error::Invalid);
        }
        self.snapshots().save(s, decode, encode)
    }
}
