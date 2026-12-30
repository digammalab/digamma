//! A live read-cache lease is the only fast path. Without it, compare all
//! bytes in bounded chunks; size and timestamps alone never prove equality.
use super::{Error, Result, SourceIo, checkpoint, require};
use std::{fs::File, io::Read, path::Path, sync::atomic::AtomicBool};

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows;

#[derive(Default)]
pub(super) struct Source {
    pub io: SourceIo,
    #[cfg(windows)]
    watch: Option<windows::Watch>,
}

impl Source {
    pub fn invalidate(&mut self) {
        #[cfg(windows)]
        {
            self.watch = None;
        }
    }

    pub fn check(&mut self, path: &Path, baseline: &[u8], cancel: &AtomicBool) -> Result<()> {
        self.io.checks += 1;
        // Deny writes and renames only for this check, not while the preview
        // waits for a decision. A writer can invalidate a cached result later.
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
            options.share_mode(FILE_SHARE_READ);
        }
        let file = options
            .open(path)
            .map_err(|e| Error::detail("source_io_error", e))?;
        #[cfg(windows)]
        if self
            .watch
            .as_ref()
            .is_some_and(|watch| watch.valid_for(path, &file))
        {
            self.io.cache_hits += 1;
            return Ok(());
        }
        self.invalidate();
        // Arm before reading, so a change during the comparison invalidates
        // the lease, too. Never retain an unverified or cancelled lease.
        #[cfg(windows)]
        let watch = windows::Watch::start(path, &file);
        compare(file, baseline, cancel, &mut self.io)?;
        #[cfg(windows)]
        {
            self.watch = watch.filter(windows::Watch::pending);
        }
        Ok(())
    }
}

pub(super) fn compare(
    mut file: File,
    baseline: &[u8],
    cancel: &AtomicBool,
    io: &mut SourceIo,
) -> Result<()> {
    let error = |e| Error::detail("source_io_error", e);
    require(
        file.metadata().map_err(error)?.len() == baseline.len() as u64,
        "source_changed",
    )?;
    let mut buffer = vec![0; 64 * 1024];
    for expected in baseline.chunks(buffer.len()) {
        checkpoint(cancel)?;
        let block = &mut buffer[..expected.len()];
        file.read_exact(block).map_err(error)?;
        io.bytes_read += block.len() as u64;
        require(block == expected, "source_changed")?;
    }
    require(
        file.read(&mut buffer[..1]).map_err(error)? == 0,
        "source_changed",
    )
}

// Detached recovery must still be able to export if the source cannot be
// opened or a second full PDF buffer no longer fits.
pub(super) fn matches_digest(path: &Path, expected: [u8; 32], cancel: &AtomicBool) -> bool {
    use sha2::{Digest, Sha256};
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut remaining = crate::pdf_buffer_budget();
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    while checkpoint(cancel).is_ok() {
        let Ok(count) = file.read(&mut buffer) else {
            return false;
        };
        if count == 0 {
            return <[u8; 32]>::from(digest.finalize()) == expected;
        }
        let Some(next) = remaining.checked_sub(count) else {
            return false;
        };
        remaining = next;
        digest.update(&buffer[..count]);
    }
    false
}
