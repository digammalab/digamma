//! A single writer for a settings directory. The request lock serializes
//! registration with publication so a late owner never replays old requests.
use std::{
    fs::{self, File, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const LIMIT: u64 = 1024 * 1024;
const MAX_FILES: usize = 4096;

pub struct Instance {
    queue: File,
    _owner: File,
}

fn file(path: PathBuf) -> io::Result<File> {
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

fn valid(paths: &[PathBuf]) -> bool {
    paths.len() <= MAX_FILES
        && paths.iter().all(|p| {
            p.is_absolute()
                && crate::is_document_path(p)
                && p.to_str().is_some_and(|s| !s.contains('\0'))
        })
}

impl Instance {
    /// A secondary launcher only publishes a request. It never loads profile
    /// state or starts a document worker. An empty list just raises the window.
    pub fn enter(directory: &Path, paths: &[PathBuf]) -> io::Result<Option<Self>> {
        fs::create_dir_all(directory)?;
        let mut queue = file(directory.join("open-requests.jsonl"))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match queue.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(e) => return Err(e.into()),
            }
        }
        let owner = file(directory.join("instance.lock"))?;
        match owner.try_lock() {
            Ok(()) => {
                queue.set_len(0)?;
                queue.unlock()?;
                Ok(Some(Self {
                    queue,
                    _owner: owner,
                }))
            }
            Err(TryLockError::WouldBlock) => {
                if !valid(paths) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let mut bytes = serde_json::to_vec(paths)?;
                bytes.push(b'\n');
                let end = queue.seek(SeekFrom::End(0))?;
                if end + bytes.len() as u64 > LIMIT {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                // Discard the unfinished tail if a previous launcher crashed.
                if end != 0 {
                    queue.rewind()?;
                    let mut old = Vec::new();
                    Read::by_ref(&mut queue).take(LIMIT).read_to_end(&mut old)?;
                    let complete = old.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                    queue.set_len(complete as u64)?;
                    queue.seek(SeekFrom::End(0))?;
                }
                queue.write_all(&bytes)?;
                Ok(None)
            }
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn take(&self) -> io::Result<Option<Vec<PathBuf>>> {
        let mut queue = &self.queue;
        if queue.metadata()?.len() == 0 {
            return Ok(None);
        }
        match queue.try_lock() {
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e),
            Ok(()) => {}
        }
        let mut bytes = Vec::new();
        let result = (|| -> io::Result<()> {
            queue.rewind()?;
            queue.take(LIMIT + 1).read_to_end(&mut bytes)?;
            queue.set_len(0)
        })();
        queue.unlock()?;
        result?;
        if bytes.len() as u64 > LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut paths = None;
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            if line.ends_with(b"\n")
                && let Ok(batch) = serde_json::from_slice::<Vec<PathBuf>>(line)
                && valid(&batch)
            {
                paths.get_or_insert_with(Vec::new).extend(batch);
            }
        }
        Ok(paths)
    }
}
