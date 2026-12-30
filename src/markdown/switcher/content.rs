//! A single cancellable search worker for the lifetime of the picker.
//! Unopened files are read lazily and cached only until the picker closes.
use super::{Arc, Duration, Instant, Note, PathBuf, mpsc};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_RESULTS: usize = 500;
const MAX_PER_NOTE: usize = 50;

pub(super) enum Source {
    Open(slint::SharedString),
    File(PathBuf),
    Cached(String),
    Bad,
}

impl Source {
    fn text(&mut self) -> Option<&str> {
        if let Self::File(path) = self {
            *self = match Note::read(path.clone()) {
                Ok((_, text)) => Self::Cached(text),
                Err(_) => Self::Bad,
            };
        }
        match self {
            Self::Open(text) => Some(text.as_str()),
            Self::Cached(text) => Some(text),
            _ => None,
        }
    }
}

pub(super) struct Hit {
    pub source: usize,
    pub line: usize,
    pub offset: usize,
    pub before: String,
    pub matched: String,
    pub after: String,
}

#[derive(Default)]
pub(super) struct Batch {
    pub hits: Vec<Hit>,
    pub skipped: usize,
    pub limited: bool,
    pub done: bool,
}

struct Job {
    query: String,
    stop: Arc<AtomicBool>,
    sender: mpsc::Sender<Batch>,
}

impl Job {
    fn run(&self, sources: &mut [Source]) {
        let mut batch = Batch::default();
        let mut bytes = 0;
        let mut total = 0;
        let mut next = Instant::now();
        for (index, source) in sources.iter_mut().enumerate() {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if total >= MAX_RESULTS || bytes >= MAX_BYTES {
                batch.limited = true;
                break;
            }
            let Some(text) = source.text() else {
                batch.skipped += 1;
                continue;
            };
            bytes += text.len();
            if bytes > MAX_BYTES {
                batch.limited = true;
                break;
            }
            let limit = MAX_PER_NOTE.min(MAX_RESULTS - total);
            let Some(hits) =
                crate::search::find_page(text, &self.query, index, limit + 1, &self.stop)
            else {
                return;
            };
            batch.limited |= hits.len() > limit;
            let (mut prev, mut line, mut line_start) = (0, 1, 0);
            for hit in hits.into_iter().take(limit) {
                let start = hit.range.start;
                for (i, _) in text[prev..start].match_indices('\n') {
                    line += 1;
                    line_start = prev + i + 1;
                }
                prev = start;
                let prefix = &text[line_start..start];
                let from = prefix.char_indices().rev().nth(27).map_or(0, |(i, _)| i);
                let before = format!("{}{}", if from > 0 { "…" } else { "" }, &prefix[from..]);
                let after: String = text[hit.range.end..]
                    .chars()
                    .take_while(|c| !matches!(c, '\r' | '\n'))
                    .take(65)
                    .collect();
                batch.hits.push(Hit {
                    source: index,
                    line,
                    offset: start - line_start,
                    before: before.replace('\t', " "),
                    matched: text[hit.range].into(),
                    after: after.replace('\t', " "),
                });
                total += 1;
            }
            if !batch.hits.is_empty() && Instant::now() >= next {
                let hits = std::mem::take(&mut batch.hits);
                if self
                    .sender
                    .send(Batch {
                        hits,
                        ..Default::default()
                    })
                    .is_err()
                {
                    return;
                }
                next = Instant::now() + Duration::from_millis(100);
            }
        }
        batch.done = true;
        let _ = self.sender.send(batch);
    }
}

struct Pending {
    stop: Arc<AtomicBool>,
    batches: mpsc::Receiver<Batch>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Search {
    jobs: mpsc::Sender<Job>,
    pending: Option<Pending>,
}

impl Search {
    pub fn new(mut sources: Vec<Source>) -> Self {
        let (jobs, queue) = mpsc::channel::<Job>();
        // A failed spawn disconnects the channel and is reported on start().
        let _ = std::thread::Builder::new()
            .name("md-search".into())
            .spawn(move || {
                while let Ok(mut job) = queue.recv() {
                    loop {
                        match queue.recv_timeout(Duration::from_millis(160)) {
                            Ok(latest) => job = latest,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                        }
                    }
                    job.run(&mut sources);
                }
            });
        Self {
            jobs,
            pending: None,
        }
    }

    pub fn start(&mut self, query: &str) -> Result<bool, &'static str> {
        self.pending = None;
        let query = query.trim();
        if query.is_empty() {
            return Ok(false);
        }
        if query.chars().count() > crate::search::MAX_QUERY_CHARS {
            return Err("Не больше 256 символов");
        }
        let (sender, batches) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        self.jobs
            .send(Job {
                query: query.chars().flat_map(char::to_lowercase).collect(),
                stop: stop.clone(),
                sender,
            })
            .map_err(|_| "Не удалось запустить поиск")?;
        self.pending = Some(Pending { stop, batches });
        Ok(true)
    }

    pub fn poll(&mut self) -> Result<Option<Batch>, &'static str> {
        let Some(pending) = &self.pending else {
            return Ok(None);
        };
        match pending.batches.try_recv() {
            Ok(batch) => {
                if batch.done {
                    self.pending = None;
                }
                Ok(Some(batch))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                Err("Поиск прерван")
            }
        }
    }
}
