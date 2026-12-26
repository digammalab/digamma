//! Incremental, local backlink search. The worker never touches UI models.
use super::*;
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};
use std::collections::{BTreeMap, HashSet};
use std::sync::mpsc::{self, Receiver};

#[derive(Clone, PartialEq)]
pub(super) struct Hit {
    pub path: PathBuf,
    pub row: usize,
    pub excerpt: String,
}
#[derive(Default)]
pub(super) struct Results {
    pub hits: Vec<Hit>,
    pub incomplete: bool,
}
#[derive(Default)]
struct Index {
    entries: BTreeMap<PathBuf, (std::time::SystemTime, u64, Vec<Hit>)>,
}
struct Scan {
    index: Index,
    results: Results,
}
struct Job {
    rx: Receiver<Scan>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
#[derive(Default)]
pub(super) struct Search {
    job: Option<Job>,
    index: Index,
    results: Results,
    next: Option<Instant>,
    pub(super) refresh: std::cell::Cell<bool>,
}

fn matches(path: &Path, text: &str, target: &Path) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    let starts = line_starts(text);
    for (event, span) in
        Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_WIKILINKS).into_offset_iter()
    {
        let Event::Start(Tag::Link {
            dest_url,
            link_type,
            ..
        }) = event
        else {
            continue;
        };
        let url = if matches!(link_type, LinkType::WikiLink { .. }) {
            dest_url.replace('%', "%25").replace("\\|", "|")
        } else {
            dest_url.to_string()
        };
        if let Ok((Some(dest), _)) = links::resolve(Some(path), &url)
            && dest.canonicalize().is_ok_and(|p| p == target)
        {
            let row = starts
                .partition_point(|&i| i <= span.start)
                .saturating_sub(1);
            if seen.insert(row) {
                let line = text[starts[row]..].split('\n').next().unwrap();
                hits.push(Hit {
                    path: path.to_owned(),
                    row,
                    excerpt: line.trim().chars().take(180).collect(),
                });
            }
        }
    }
    hits
}

fn scan(
    target: &Path,
    root: &Path,
    drafts: BTreeMap<PathBuf, String>,
    mut old: Index,
    cancel: &std::sync::atomic::AtomicBool,
) -> Scan {
    let mut index = Index::default();
    let mut results = Results::default();
    let mut budget = 128 * 1024 * 1024u64;
    let mut seen = HashSet::from([target.to_owned()]);
    for (path, text) in drafts {
        if path.starts_with(root) && seen.insert(path.clone()) {
            if text.len() as u64 > budget || results.hits.len() >= 2000 {
                results.incomplete = true;
                break;
            }
            budget -= text.len() as u64;
            results.hits.extend(matches(&path, &text, target));
        }
    }
    let complete = folder::visit(root, |path| {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) || results.hits.len() >= 2000 {
            return false;
        }
        if seen.contains(&path) {
            return true;
        }
        let Ok(meta) = path.metadata() else {
            results.incomplete = true;
            return true;
        };
        if meta.len() > 4 * 1024 * 1024 {
            results.incomplete = true;
            return true;
        }
        if meta.len() > budget {
            return false;
        }
        budget -= meta.len();
        let stamp = meta.modified().ok();
        // Keep only matches and a file stamp. A removed file simply disappears
        // from the next index. Dirty editor buffers never enter the disk cache.
        let hits = if let Some((modified, len, hits)) = old.entries.remove(&path)
            && stamp == Some(modified)
            && len == meta.len()
        {
            hits
        } else {
            let Ok((_, text)) = Note::read(path.clone()) else {
                results.incomplete = true;
                return true;
            };
            matches(&path, &text, target)
        };
        results.hits.extend(hits.iter().cloned());
        if let Some(time) = stamp {
            index.entries.insert(path, (time, meta.len(), hits));
        }
        true
    });
    results.incomplete |= !complete || results.hits.len() > 2000;
    results.hits.truncate(2000);
    results
        .hits
        .sort_by(|a, b| a.path.cmp(&b.path).then(a.row.cmp(&b.row)));
    Scan { index, results }
}

impl State {
    pub(super) fn reset_search(&mut self) {
        self.search = Search::default();
        self.view.references = Default::default();
        self.view.report = Default::default();
        let chosen = crate::library::notes_root();
        self.view.custom_root = chosen.is_some();
        let effective = self
            .file
            .path
            .as_deref()
            .map(|p| folder::scope(p, chosen.as_deref()))
            .or(chosen.clone());
        self.view.root_label = match effective {
            Some(p) if chosen.as_ref() == Some(&p) => format!("Корень · {}", folder::display(&p)),
            Some(p) if chosen.is_some() => format!("Вне корня · {}", folder::display(&p)),
            Some(p) => format!("Папка заметки · {}", folder::display(&p)),
            None => "Папка заметки".to_string(),
        }
        .into();
    }

    fn poll_links(&mut self, ui: &AppWindow) {
        let Some(job) = &self.search.job else { return };
        let scan = match job.rx.try_recv() {
            Ok(v) => v,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => Scan {
                index: Index::default(),
                results: Results {
                    incomplete: true,
                    ..Default::default()
                },
            },
        };
        self.search.job = None;
        self.search.index = scan.index;
        self.search.next = Some(Instant::now() + Duration::from_secs(4));
        let result = scan.results;
        let report = format!(
            "{} совп.{}",
            result.hits.len(),
            if result.incomplete {
                " · неполный поиск"
            } else {
                ""
            }
        );
        if self.search.results.hits == result.hits && self.view.report == report.as_str() {
            return;
        }
        let labels = result
            .hits
            .iter()
            .map(|h| {
                let p = self
                    .file
                    .path
                    .as_deref()
                    .and_then(|b| folder::relative(b, &h.path))
                    .unwrap_or_else(|| h.path.clone());
                format!("{} · {}     {}", p.display(), h.row + 1, h.excerpt).into()
            })
            .collect::<Vec<slint::SharedString>>();
        self.view.references = ModelRc::new(VecModel::from(labels));
        self.view.report = report.into();
        self.search.results = result;
        self.sync(ui)
    }
}

// Called by the existing UI timer. No worker runs while the panel is closed.
// Start immediately on a tab switch so draft edits supersede earlier results.
pub(crate) fn refresh_links(ui: &AppWindow, tabs: &mut TabManager) {
    let Some(n) = tabs.active_mut().and_then(|s| s.markdown.as_mut()) else {
        return;
    };
    if !n.view.refs_open {
        return;
    }
    if n.search.refresh.replace(false) {
        n.search.next = None;
        n.search.job = None;
    }
    n.poll_links(ui);
    if n.search.job.is_some() || n.search.next.is_some_and(|at| Instant::now() < at) {
        return;
    }
    let Some(target) = n.file.path.clone() else {
        if n.view.report != "Сначала сохраните заметку" {
            n.view.report = "Сначала сохраните заметку".into();
            n.sync(ui);
        }
        return;
    };
    let root = folder::scope(&target, crate::library::notes_root().as_deref());
    let old = std::mem::take(&mut n.search.index);
    let drafts = (0..tabs.len())
        .filter_map(|i| {
            let note = tabs.session_at(i)?.markdown.as_ref()?;
            let path = note.file.path.as_ref()?;
            if !note.dirty() || *path == target || !path.starts_with(&root) {
                return None;
            }
            Some((path.clone(), note.text.to_string()))
        })
        .collect();
    let (tx, rx) = mpsc::channel();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = cancel.clone();
    let started = std::thread::Builder::new()
        .name("md-backlinks".into())
        .spawn(move || {
            let _ = tx.send(scan(&target, &root, drafts, old, &stop));
        });
    let n = tabs.active_mut().unwrap().markdown.as_mut().unwrap();
    if started.is_ok() {
        n.search.job = Some(Job { rx, cancel });
        if n.view.report.is_empty() {
            n.view.report = "Поиск…".into();
            n.sync(ui)
        }
    } else {
        n.search.next = Some(Instant::now() + Duration::from_secs(10));
        n.view.report = "Поиск недоступен".into();
        n.sync(ui)
    }
}

pub(super) fn setup(
    ui: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    viewport: &std::sync::Arc<RenderViewport>,
) {
    let weak = ui.as_weak();
    let tabs = tabs.clone();
    let viewport = viewport.clone();
    ui.on_md_refs(move |token, index| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_md_token() != token {
            return;
        }
        if index >= 0 {
            let hit = tabs
                .borrow()
                .active()
                .and_then(|s| s.markdown.as_ref())
                .and_then(|n| n.search.results.hits.get(index as usize))
                .cloned();
            if let Some(hit) = hit {
                let result = folder::linked(&ui, &tabs, &viewport, hit.path);
                if let Some(n) = tabs
                    .borrow_mut()
                    .active_mut()
                    .and_then(|s| s.markdown.as_mut())
                {
                    if let Err(e) = result {
                        n.view.status = e.to_string().into()
                    } else {
                        if n.render_at.is_some() {
                            n.render()
                        }
                        n.view.source = false;
                        n.focus(hit.row as i32, 0, 0);
                        n.view.status = format!("Обратная ссылка · строка {}", hit.row + 1).into();
                    }
                    n.sync(&ui)
                }
            }
            return;
        }

        if index == -3 || index == -4 {
            folder::choose(&ui, &tabs, index == -4);
            return;
        }
        let mut st = tabs.borrow_mut();
        let Some(n) = st.active_mut().and_then(|s| s.markdown.as_mut()) else {
            return;
        };
        if index == -1 && n.view.refs_open {
            n.view.refs_open = false;
            n.reset_search();
            n.sync(&ui);
            return;
        }
        n.view.refs_open = true;
        n.reset_search();
        n.sync(&ui);
        refresh_links(&ui, &mut st);
    });
}
