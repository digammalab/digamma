//! Profile data follows document content, not its path or modification time.
use std::{
    cell::RefCell,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

const EDGE: u64 = 1024 * 1024;
const SAMPLE: u64 = 64 * 1024;
const SAMPLES: u64 = 16;
const LIMIT: u64 = 2 * EDGE + SAMPLES * SAMPLE;

// OCR processes one page at a time. Avoid re-reading the same large book on
// every page. Never reuse the cached value for a different path/revision.
thread_local! {
    static LAST: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

/// Bounded read: length, both ends and evenly spaced samples of large files.
fn fingerprint(path: &Path, revision: &str, stat: &fs::Metadata) -> io::Result<String> {
    let cacheable = stat.len() > LIMIT && stat.modified().is_ok();
    if cacheable
        && let Some(key) = LAST.with_borrow(|slot| {
            slot.as_ref()
                .filter(|(rev, _)| rev == revision)
                .map(|(_, key)| key.clone())
        })
    {
        return Ok(key);
    }
    let mut file = File::open(path)?;
    let len = stat.len();
    let mut data = Vec::with_capacity(len.min(LIMIT) as usize + 8);
    data.extend(len.to_le_bytes());
    let mut take = |at: u64, size: u64| -> io::Result<()> {
        file.seek(SeekFrom::Start(at))?;
        let offset = data.len();
        data.resize(offset + size as usize, 0);
        file.read_exact(&mut data[offset..])
    };
    if len <= LIMIT {
        take(0, len)?;
    } else {
        take(0, EDGE)?;
        let step = (len - 2 * EDGE) / SAMPLES;
        for i in 0..SAMPLES {
            take(EDGE + i * step, SAMPLE)?;
        }
        take(len - EDGE, EDGE)?;
    }
    let after = file.metadata()?;
    if after.len() != len || after.modified().ok() != stat.modified().ok() {
        return Err(io::Error::other("Документ изменился при чтении"));
    }
    let key = paperflow_edit::hex(&paperflow_edit::digest(&data));
    if cacheable {
        LAST.set(Some((revision.to_owned(), key.clone())));
    }
    Ok(key)
}

fn lock(path: &Path) -> io::Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    file.try_lock()?;
    Ok(file)
}

/// Returns `<root>/<content key>.json`, moving data stored under the old
/// path+mtime key on first access. Promote only the authoritative record,
/// while holding the same locks as the old and new profile writers.
pub fn profile_file(document: &Path, root: &Path) -> io::Result<PathBuf> {
    let stat = fs::metadata(document)?;
    let old_key = format!("{:?}:{}:{:?}", document, stat.len(), stat.modified().ok());
    let old = root.join(format!(
        "{}.json",
        paperflow_edit::hex(&paperflow_edit::digest(old_key.as_bytes()))
    ));
    let revision = format!("{old_key}:{:?}", stat.created().ok());
    let new = root.join(format!("{}.json", fingerprint(document, &revision, &stat)?));
    let pages = old.with_extension("pages");
    if !old.try_exists()? && !pages.try_exists()? {
        return Ok(new);
    }
    let _legacy = lock(&old)?;
    let _current = lock(&new)?;
    if new.try_exists()? || new.with_extension("pages").try_exists()? {
        // Two formerly independent copies may already have different notes.
        // Preserve the profile of this exact path in this case.
        return Ok(if old.try_exists()? || pages.try_exists()? {
            old
        } else {
            new
        });
    }
    if pages.try_exists()? {
        // On interruption the obsolete v1 JSON can remain beside the live
        // directory. Never let it reappear after "Remove recognized text".
        if old.try_exists()? {
            fs::rename(&old, old.with_extension("superseded"))?;
        }
        if fs::rename(&pages, new.with_extension("pages")).is_err() {
            return Ok(old);
        }
    } else if old.try_exists()? && fs::rename(&old, &new).is_err() {
        return Ok(old);
    }
    Ok(new)
}
