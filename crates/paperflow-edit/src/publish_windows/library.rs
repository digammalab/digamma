//! Save-in-place is restricted to the active library. Ordinary Save As still
//! uses the no-clobber publication primitive in the parent module.
use crate::{Error, Result, checkpoint, require, save};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr,
    sync::atomic::AtomicBool,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION as Info, DELETE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileDispositionInfo, GetFileInformationByHandle, ReplaceFileW, SetFileAttributesW,
    SetFileInformationByHandle,
};

const MARKER: &str = ".digammalib";

fn info(file: &File) -> io::Result<Info> {
    let mut value = Info::default();
    // SAFETY: the live file owns this handle, and value is writable throughout.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut value) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

fn same(a: &Info, b: &Info) -> bool {
    a.dwVolumeSerialNumber == b.dwVolumeSerialNumber
        && a.nFileIndexHigh == b.nFileIndexHigh
        && a.nFileIndexLow == b.nFileIndexLow
        && b.nNumberOfLinks == 1
        && b.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

// Keep directory handles without FILE_SHARE_DELETE until the swap finishes.
fn pin(dir: &Path) -> Result<File> {
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)
        .map_err(|_| Error::new("save_library_path"))?;
    require(
        file.metadata().is_ok_and(|m| m.is_dir())
            && info(&file).is_ok_and(|i| i.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0),
        "save_library_path",
    )?;
    Ok(file)
}

fn check_library(root: &Path, path: &Path) -> Result<(PathBuf, Vec<File>)> {
    let bad = || Error::new("save_library_path");
    let mut pins = vec![pin(root)?];
    let root = root.canonicalize().map_err(|_| bad())?;
    let pdf = path
        .canonicalize()
        .map_err(|_| Error::new("source_changed"))?;
    let parent = pdf.parent().ok_or_else(bad)?;
    require(
        // The session is bound to the canonical path on open/adoption. A
        // new link or junction must not redirect Ctrl+S to a different book.
        pdf == path
            && parent.starts_with(&root)
            && !pdf
                .components()
                .any(|c| c.as_os_str().eq_ignore_ascii_case(MARKER))
            && pdf
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("pdf"))
            && pdf
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| !s.contains(':')),
        "save_library_path",
    )?;
    let mut dir = root.clone();
    for part in parent.strip_prefix(&root).map_err(|_| bad())? {
        dir.push(part);
        pins.push(pin(&dir)?);
    }
    let marker = root.join(MARKER);
    pins.push(pin(&marker)?);
    require(
        has_index(&marker) && path.canonicalize().is_ok_and(|p| p == pdf),
        "save_library_path",
    )?;
    Ok((pdf, pins))
}

fn has_index(marker: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    ["index.json", "index.backup.json"].iter().any(|name| {
        marker
            .join(name)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
    })
}

fn source(path: &Path) -> Result<(File, Info)> {
    let busy = |e| Error::detail("save_source_busy", e);
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Error::new("source_changed")
            } else {
                busy(e)
            }
        })?;
    let value = info(&file).map_err(busy)?;
    require(
        value.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "save_library_path",
    )?;
    require(value.nNumberOfLinks == 1, "save_library_links")?;
    Ok((file, value))
}

fn compare(mut file: &File, original: &[u8], cancel: &AtomicBool) -> Result<()> {
    let busy = |e| Error::detail("save_source_busy", e);
    require(
        file.metadata().map_err(busy)?.len() == original.len() as u64,
        "source_changed",
    )?;
    let mut buffer = vec![0; 64 * 1024];
    for block in original.chunks(buffer.len()) {
        checkpoint(cancel)?;
        file.read_exact(&mut buffer[..block.len()]).map_err(busy)?;
        require(&buffer[..block.len()] == block, "source_changed")?;
    }
    Ok(())
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

// A competing rename is possible despite the write guard. Never delete the
// displaced file unless its identity matches the still-open, verified source.
fn retire(backup: &Path, expected: &Info) -> Result<Option<PathBuf>> {
    let conflict = || Error::detail("save_library_conflict", backup.display());
    let file = File::options()
        .access_mode(FILE_GENERIC_READ | DELETE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(backup)
        .map_err(|_| conflict())?;
    if !same(expected, &info(&file).map_err(|_| conflict())?) {
        return Err(conflict());
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: only the verified backup handle is marked for deletion.
    let removed = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            ptr::from_ref(&disposition).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    };
    Ok((removed == 0).then(|| backup.to_owned()))
}

pub(crate) fn update(
    root: &Path,
    path: &Path,
    original: &[u8],
    current: &[u8],
    cancel: &AtomicBool,
    validate: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<save::Published> {
    let (output, _pins) = check_library(root, path)?;
    let (guard, expected) = source(&output)?;
    compare(&guard, original, cancel)?;
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| Error::new("save_temporary_collision"))?;
    let dir = output.with_file_name(format!(".digamma-save-{:032x}", u128::from_le_bytes(id)));
    fs::create_dir(&dir).map_err(|e| Error::detail("save_io_error", e))?;
    let checked = dir.join("checked.pdf");
    let backup = dir.join("previous.pdf");
    let mut clean_stage = false;
    let result = (|| {
        let _dir = pin(&dir)?;
        save::copy(&output, &checked, current, cancel, validate)?;
        clean_stage = true;
        // Verify the source path again after the potentially long native audit.
        require(has_index(&root.join(MARKER)), "save_library_path")?;
        let (_live, now) = source(&output)?;
        require(same(&expected, &now), "source_changed")?;
        let target = wide(&output);
        let replacement = wide(&checked);
        let saved = wide(&backup);
        let flags = expected.dwFileAttributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM);
        let flags = if flags == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            flags
        };
        // SAFETY: these are live, NUL-terminated UTF-16 paths in pinned folders.
        if unsafe { SetFileAttributesW(replacement.as_ptr(), flags) } == 0 {
            return Err(Error::detail(
                "save_publish_error",
                io::Error::last_os_error(),
            ));
        }
        checkpoint(cancel)?;
        // SAFETY: all paths remain live during the call. A distinct backup is
        // mandatory even on failure (ERROR_UNABLE_TO_MOVE_REPLACEMENT_2).
        if unsafe {
            ReplaceFileW(
                target.as_ptr(),
                replacement.as_ptr(),
                saved.as_ptr(),
                0,
                ptr::null(),
                ptr::null(),
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(1177) || backup.try_exists().unwrap_or(true) {
                clean_stage = false;
                return Err(Error::detail("save_library_conflict", backup.display()));
            }
            return Err(Error::detail("save_publish_error", error));
        }
        clean_stage = false;
        // ReplaceFileW opens the staged name itself. Before releasing the old
        // version, check the exact bytes that reached the target. Cancellation
        // after publication must not turn a successful save into a failed one.
        let conflict = |_| Error::detail("save_library_conflict", backup.display());
        let (published, _) = source(&output).map_err(conflict)?;
        compare(&published, current, &AtomicBool::new(false)).map_err(conflict)?;
        let temporary_left = retire(&backup, &expected)?;
        Ok(save::Published {
            output,
            temporary_left,
        })
    })();
    drop(guard);
    if clean_stage {
        let _ = fs::remove_file(checked);
    }
    let _ = fs::remove_dir(dir);
    result
}
