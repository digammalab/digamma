//! Shared two-slot persistence. Callers own the bounded versioned schema.
use crate::settings::Error;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
static NEXT: AtomicU64 = AtomicU64::new(1);
pub type Slots<T> = [Result<Option<(u64, T)>, Error>; 2];
type Decode<T> = fn(&[u8]) -> Result<(u64, T), Error>;
pub struct Store {
    pub directory: PathBuf,
    pub files: [&'static str; 2],
    pub lock: &'static str,
    pub prefix: &'static str,
    pub max_bytes: u64,
}
impl Store {
    pub fn slots<T>(&self, decode: Decode<T>) -> Slots<T> {
        self.files.map(|name| {
            let file = match File::open(self.directory.join(name)) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let mut bytes = Vec::new();
            file.take(self.max_bytes + 1).read_to_end(&mut bytes)?;
            decode(&bytes).map(Some)
        })
    }
    pub fn save<T: PartialEq>(
        &self,
        value: &T,
        decode: Decode<T>,
        encode: impl FnOnce(u64, &T) -> Result<Vec<u8>, Error>,
    ) -> Result<(), Error> {
        self.save_with(value, decode, encode, File::write_all, |from, to| {
            fs::rename(from, to)
        })
    }

    fn save_with<T: PartialEq>(
        &self,
        value: &T,
        decode: Decode<T>,
        encode: impl FnOnce(u64, &T) -> Result<Vec<u8>, Error>,
        write: impl FnOnce(&mut File, &[u8]) -> std::io::Result<()>,
        replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<(), Error> {
        fs::create_dir_all(&self.directory)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join(self.lock))?;
        lock.try_lock().map_err(|_| Error::Busy)?;
        let slots = self.slots(decode);
        if slots.iter().any(|s| matches!(s, Err(Error::FutureVersion))) {
            return Err(Error::FutureVersion);
        }
        if slots.iter().any(|s| matches!(s, Err(Error::TooLarge))) {
            return Err(Error::TooLarge);
        }
        if let Some(e) = slots.iter().find_map(|s| match s {
            Err(Error::Io(e)) => Some(e),
            _ => None,
        }) {
            return Err(Error::Io(std::io::Error::new(
                e.kind(),
                "Profile snapshot unavailable",
            )));
        }
        let best = slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().ok()?.as_ref().map(|r| (i, r.0)))
            .max_by_key(|r| r.1);
        let (target, sequence) = match best {
            Some((i, seq)) => (1 - i, seq.checked_add(1).ok_or(Error::Sequence)?),
            None => (0, 1),
        };
        let bytes = encode(sequence, value)?;
        if bytes.len() as u64 > self.max_bytes {
            return Err(Error::TooLarge);
        }
        let temp = self.directory.join(format!(
            ".{}-{}-{}.tmp",
            self.prefix,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let result = (|| {
            write(&mut file, &bytes)?;
            file.sync_all()?;
            drop(file);
            let (reread_sequence, reread) = decode(&fs::read(&temp)?)?;
            if reread_sequence != sequence || reread != *value {
                return Err(Error::Invalid);
            }
            let target = self.directory.join(self.files[target]);
            // Both paths share a directory. Never unlink the previous slot first:
            // a failed rename must leave both committed versions in place.
            replace(&temp, &target)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}
