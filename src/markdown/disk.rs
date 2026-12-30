//! The file on disk is independent of the current draft. Never reload on a timer.
use super::*;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::SystemTime;

pub(super) fn prefer_crlf(text: &str) -> bool {
    let pairs = text.matches("\r\n").count();
    let lines = text.bytes().filter(|b| *b == b'\n').count();
    pairs * 2 > lines
        || (pairs * 2 == lines
            && text
                .split_once('\n')
                .is_some_and(|(s, _)| s.ends_with('\r')))
}

pub(super) fn encode_lines(bytes: &mut Vec<u8>, original: &[u8], text: &str, crlf: bool) {
    let before = std::str::from_utf8(original).unwrap_or_default();
    let before = before.strip_prefix('\u{feff}').unwrap_or(before);
    let original_lines = before.split_inclusive('\n');
    let edited = text.split_inclusive('\n');
    let old_len = original_lines.clone().count();
    let new_len = edited.clone().count();
    // Keep an unchanged suffix aligned after adding or removing lines. No
    // per-line allocation or quadratic diff for notes with millions of LFs.
    let suffix = if old_len != new_len {
        original_lines
            .clone()
            .rev()
            .zip(edited.clone().rev())
            .take_while(|(a, b)| {
                a.trim_end_matches(['\r', '\n']) == b.trim_end_matches(['\r', '\n'])
            })
            .count()
    } else {
        0
    };
    let mut before = original_lines;
    for (i, line) in edited.enumerate() {
        if i == new_len - suffix && old_len > new_len {
            before.nth(old_len - new_len - 1);
        }
        let inserted = (old_len - suffix..new_len - suffix).contains(&i);
        let old = if inserted { None } else { before.next() };
        if let Some(content) = line.strip_suffix('\n') {
            bytes.extend_from_slice(content.strip_suffix('\r').unwrap_or(content).as_bytes());
            if old
                .filter(|s| s.ends_with('\n'))
                .map_or(crlf, |s| s.ends_with("\r\n"))
            {
                bytes.push(b'\r');
            }
            bytes.push(b'\n');
        } else {
            bytes.extend_from_slice(line.as_bytes());
        }
    }
}

pub(super) fn missing() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "Заметка удалена или перемещена. Текст остался в редакторе. Верните файл на место или выберите «Сохранить как…».",
    )
}

pub(super) fn replace(
    temp: tempfile::NamedTempFile,
    path: &Path,
    original: &[u8],
) -> io::Result<()> {
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
        // Deny in-place writers. The Windows publisher checks which file was
        // actually displaced since sharing DELETE permits a concurrent rename.
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    let guard = options.open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            missing()
        } else {
            e
        }
    })?;
    if Note::read_limited(&guard, guard.metadata()?.len())? != original {
        return Err(io::Error::other(
            "Файл изменён другой программой. Перечитайте его или выберите «Сохранить как…» для своей версии.",
        ));
    }
    #[cfg(windows)]
    {
        windows::publish(temp, path, guard, original)
    }
    #[cfg(not(windows))]
    temp.persist(path).map(|_| ()).map_err(|e| e.error)
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::pick_new_path;

#[cfg(not(windows))]
pub(super) fn pick_new_path(suggestion: &Path) -> io::Result<Option<PathBuf>> {
    let mut dialog = rfd::FileDialog::new()
        .set_title("Сохранить заметку под новым именем")
        .add_filter("Markdown", &["md", "markdown"])
        .set_file_name(suggestion.file_name().unwrap_or_default().to_string_lossy());
    if let Some(dir) = suggestion.parent().filter(|d| d.is_absolute()) {
        dialog = dialog.set_directory(folder::display(dir));
    }
    Ok(dialog.save_file())
}

type Stamp = (SystemTime, u64);
struct Probe {
    stamp: Option<Stamp>,
    bytes: Option<io::Result<Vec<u8>>>,
}

fn inspect(path: &Path, previous: Option<Stamp>) -> Probe {
    let stamp = std::fs::metadata(path)
        .ok()
        .and_then(|m| Some((m.modified().ok()?, m.len())));
    let bytes = (stamp.is_none() || stamp != previous).then(|| Note::read_bytes(path));
    Probe { stamp, bytes }
}

#[derive(Default)]
pub(super) struct Watch {
    next: Option<Instant>,
    pending: Option<Receiver<Probe>>,
    review: Option<review::Session>,
    stamp: Option<Stamp>,
}

impl Watch {
    fn poll(&mut self, path: &Path, original: &[u8]) -> Option<(&'static str, bool)> {
        if let Some(pending) = &self.pending {
            let result = pending.try_recv();
            if matches!(result, Err(TryRecvError::Empty)) {
                return None;
            }
            self.pending = None;
            let probe = result.ok()?;
            let result = probe.bytes?;
            self.stamp = if result.is_ok() { probe.stamp } else { None };
            return Some(match result {
                Ok(bytes) if bytes == original => ("", false),
                Ok(_) => ("Заметка изменена на диске", true),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    ("Файл удалён или перемещён", false)
                }
                Err(_) => ("Не удалось прочитать файл", false),
            });
        }
        let now = Instant::now();
        if self.next.is_some_and(|t| t > now) {
            return None;
        }
        self.next = Some(now + Duration::from_secs(2));
        let (tx, rx) = mpsc::channel();
        let path = path.to_owned();
        let stamp = self.stamp;
        // Only visible notes are polled. A stalled network path must not
        // block the UI or start more reads while this request is pending.
        if std::thread::Builder::new()
            .name("md-disk".into())
            .spawn(move || {
                let _ = tx.send(inspect(&path, stamp));
            })
            .is_ok()
        {
            self.pending = Some(rx);
        }
        None
    }
}

impl State {
    pub(super) fn clear_watch(&mut self) {
        self.watch = Watch::default();
        self.view.disk_warning = Default::default();
        self.view.can_reload = false;
    }

    pub(super) fn check_disk(&mut self, ui: &AppWindow) {
        if ui.get_md_diff_open() {
            return;
        }
        self.watch.review = None;
        if let Some(path) = self.file.path.as_deref()
            && let Some((warning, can_reload)) = self.watch.poll(path, &self.file.original)
            && self.view.disk_warning != warning
        {
            self.view.disk_warning = warning.into();
            self.view.can_reload = can_reload;
            self.sync_tab(ui);
        }
    }

    fn accept_disk(&mut self, file: Note, text: String) {
        self.checkpoint();
        self.file = file;
        self.change(text.into());
        self.render();
        self.mark_clean();
        self.focus(self.view.row, self.view.col, self.view.caret);
        self.view.source_caret = self.source_position();
        self.view.nav_jump = self.view.nav_jump.wrapping_add(1);
        self.reset_search();
        self.completion = Default::default();
    }
}

mod diff;
pub(super) mod review;
