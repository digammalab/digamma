//! Publish only fully written, synced and validated bytes, without replacing a
//! directory entry. No native handles, dialogs or session mutation live here.
use crate::{Error, Result, checkpoint, require};
#[cfg(any(not(windows), test))]
use std::fs;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(1);

/// On Windows deny writers/deletion from the initial source comparison through
/// publication. A pre-existing writer makes opening fail, rather than silently
/// claiming that the comparison closed the race. Changed/missing sources can be
/// recovered to a DISTINCT new copy; they are never written by this module.
pub(crate) struct SourceGuard {
    _file: Option<File>,
    pub changed: bool,
}
impl SourceGuard {
    pub fn open(path: &Path, original: &[u8]) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1); // FILE_SHARE_READ; deny WRITE and DELETE.
        }
        match options.open(path) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                let same = (&mut file)
                    .take(original.len() as u64 + 1)
                    .read_to_end(&mut bytes)
                    .is_ok_and(|_| bytes == original);
                Ok(Self {
                    _file: Some(file),
                    changed: !same,
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                _file: None,
                changed: true,
            }),
            Err(error) => Err(Error::detail("save_source_busy", error)),
        }
    }
}

pub(crate) struct Published {
    pub output: PathBuf,
    pub temporary_left: Option<PathBuf>,
}
struct Temporary {
    file: Option<File>,
    path: PathBuf,
    #[cfg(windows)]
    delete_pending: bool,
}
impl Temporary {
    fn create(parent: &Path) -> Result<Self> {
        for _ in 0..32 {
            let path = parent.join(format!(
                ".paperflow-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
                };
                options
                    .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
                    .share_mode(1);
            }
            match options.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        // Only the creator knows that this object is disposable.
                        // Never infer ownership from a name, age or recycled PID.
                        // Providers without disposition support can still publish.
                        #[cfg(windows)]
                        delete_pending: crate::publish_windows::delete_on_close(&file, true)
                            .is_ok(),
                        file: Some(file),
                        path,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(Error::detail("save_io_error", error)),
            }
        }
        Err(Error::new("save_temporary_collision"))
    }
    fn cleanup(&mut self) -> Option<PathBuf> {
        let file = self.file.take()?;
        #[cfg(windows)]
        {
            // A failed rename can leave deletion disarmed. Reapply it before
            // closing, never remove by path after releasing the handle.
            crate::publish_windows::delete_on_close(&file, true)
                .err()
                .map(|_| self.path.clone())
        }
        #[cfg(not(windows))]
        {
            drop(file);
            match fs::remove_file(&self.path) {
                Ok(()) => None,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => Some(self.path.clone()),
            }
        }
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn destination(source: &Path, output: &Path) -> Result<PathBuf> {
    let name = output
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(|| Error::new("save_invalid_name"))?;
    // Reject Windows aliases/ADS/device names even when testing on another OS.
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    require(
        name.to_ascii_lowercase().ends_with(".pdf")
            && !name.ends_with(['.', ' '])
            && !name.chars().any(|c| c < ' ' || "<>:\"/\\|?*".contains(c))
            && !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !(stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(stem.as_bytes()[3], b'1'..=b'9')),
        "save_invalid_name",
    )?;
    let parent = output
        .parent()
        .filter(|v| !v.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = parent
        .canonicalize()
        .map_err(|e| Error::detail("save_io_error", e))?;
    let result = parent.join(name);
    #[cfg(windows)]
    let same = result.to_string_lossy().to_lowercase() == source.to_string_lossy().to_lowercase();
    #[cfg(not(windows))]
    let same = result == source;
    require(!same, "save_original_path")?;
    Ok(result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Write,
    Sync,
    Validate,
    Publish,
    Published,
}

pub(crate) fn validation_error(error: Error) -> Error {
    // Cancellation during validation is still before the publication point.
    if error.code == "cancelled" {
        error
    } else {
        Error::detail("save_validation_failed", error)
    }
}

pub(crate) fn copy(
    source: &Path,
    output: &Path,
    bytes: &[u8],
    cancel: &AtomicBool,
    validate: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<Published> {
    transaction(source, output, bytes, cancel, validate, |_| Ok(()))
}
fn transaction(
    source: &Path,
    output: &Path,
    bytes: &[u8],
    cancel: &AtomicBool,
    validate: impl FnOnce(&[u8]) -> Result<()>,
    mut hook: impl FnMut(Step) -> Result<()>,
) -> Result<Published> {
    checkpoint(cancel)?;
    require(
        bytes.len() <= crate::pdf_buffer_budget(),
        "candidate_bytes_limit",
    )?;
    let output = destination(source, output)?;
    // Advisory early check only; publication below is the authoritative no-clobber
    // publication even if someone creates the chosen name during validation.
    require(
        !output
            .try_exists()
            .map_err(|e| Error::detail("save_io_error", e))?,
        "output_already_exists",
    )?;
    let mut temporary = Temporary::create(output.parent().unwrap())?;
    let file = temporary.file.as_mut().unwrap();
    for chunk in bytes.chunks(64 * 1024) {
        checkpoint(cancel)?;
        hook(Step::Write)?;
        file.write_all(chunk)
            .map_err(|e| Error::detail("save_io_error", e))?;
    }
    hook(Step::Sync)?;
    file.sync_all()
        .map_err(|e| Error::detail("save_io_error", e))?;
    checkpoint(cancel)?;
    // Re-read the on-disk file, not just the input buffer passed by the caller.
    file.seek(SeekFrom::Start(0))
        .map_err(|e| Error::detail("save_io_error", e))?;
    let mut written = Vec::new();
    file.take(crate::pdf_buffer_budget() as u64 + 1)
        .read_to_end(&mut written)
        .map_err(|e| Error::detail("save_io_error", e))?;
    require(written == bytes, "save_bytes_mismatch")?;
    hook(Step::Validate)?;
    validate(&written)?;
    checkpoint(cancel)?;
    hook(Step::Publish)?;
    checkpoint(cancel)?;
    // Windows renames the exact owned handle, ReplaceIfExists=false, without
    // closing its writer/delete exclusion or requiring hard-link support.
    #[cfg(windows)]
    let publication = crate::publish_windows::publish(
        temporary.file.as_ref().unwrap(),
        &output,
        temporary.delete_pending,
    );
    #[cfg(not(windows))]
    let publication = fs::hard_link(&temporary.path, &output);
    publication.map_err(|e| {
        Error::detail(
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "output_already_exists"
            } else {
                "save_publish_error"
            },
            e,
        )
    })?;
    // Publication is the commit point. Cancellation/I/O after it must never be
    // reported as a failed save; a complete checked copy is already visible.
    #[cfg(windows)]
    {
        // The handle now names the destination. Disarm Drop before any callback.
        temporary.file.take();
    }
    let _ = hook(Step::Published);
    let temporary_left = temporary.cleanup();
    Ok(Published {
        output,
        temporary_left,
    })
}
