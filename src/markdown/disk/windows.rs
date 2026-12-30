use super::*;
use std::ffi::{OsStr, OsString};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::OpenOptionsExt,
    io::AsRawHandle,
};
use std::ptr::null;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_DISPOSITION_INFO,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ, FileDispositionInfo,
    GetFileInformationByHandle, ReplaceFileW, SetFileAttributesW, SetFileInformationByHandle,
};
use windows_sys::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_HIDEREADONLY, OFN_NOCHANGEDIR,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

fn identity(guard: &std::fs::File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the live guard owns this handle and info is an initialized output buffer.
    if unsafe { GetFileInformationByHandle(guard.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

// Delete only the handle we checked. Opening a second time by name could
// remove another writer's replacement instead of the verified backup.
fn retire_backup(
    path: &Path,
    expected: &BY_HANDLE_FILE_INFORMATION,
    original: &[u8],
) -> io::Result<()> {
    let file = std::fs::File::options()
        .read(true)
        .access_mode(FILE_GENERIC_READ | DELETE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let actual = identity(&file)?;
    if actual.dwVolumeSerialNumber != expected.dwVolumeSerialNumber
        || actual.nFileIndexHigh != expected.nFileIndexHigh
        || actual.nFileIndexLow != expected.nFileIndexLow
        || actual.nNumberOfLinks != 1
        || actual.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || Note::read_limited(&file, file.metadata()?.len())? != original
    {
        return Err(io::Error::other(
            "Файл изменён другой программой во время сохранения.",
        ));
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the live file handle has DELETE access and the input points to
    // the initialized disposition structure for the duration of this call.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn publish(
    temp: tempfile::NamedTempFile,
    path: &Path,
    guard: std::fs::File,
    original: &[u8],
) -> io::Result<()> {
    let info = identity(&guard)?;
    if info.nNumberOfLinks > 1 {
        return Err(io::Error::other(
            "У файла несколько жёстких ссылок. Чтобы сохранить их, выберите «Сохранить как…» и укажите новое имя.",
        ));
    }
    let mut staged = temp.into_temp_path();
    let target = wide(path);
    let replacement = wide(staged.as_os_str());
    let flags = info.dwFileAttributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM);
    // NamedTempFile creates FILE_ATTRIBUTE_TEMPORARY. Do not retain it in a document.
    let flags = if flags == 0 {
        FILE_ATTRIBUTE_NORMAL
    } else {
        flags
    };
    // SAFETY: the terminated UTF-16 path is valid throughout this call.
    if unsafe { SetFileAttributesW(replacement.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // Reserve a fresh directory, never a pre-existing backup name. Do not
    // recursively clean it up: even a failed ReplaceFileW can move the source
    // there (1177), and without a backup 1176 can lose the original entirely.
    let dir = tempfile::Builder::new()
        .prefix(".digamma-save-")
        .tempdir_in(path.parent().ok_or_else(|| io::Error::other("Нет папки"))?)?
        .keep();
    let backup = dir.join("previous.md");
    let saved = wide(&backup);
    // SAFETY: all three terminated UTF-16 paths remain live during the call.
    // ReplaceFileW merges the existing ACL, creation time and named streams.
    if unsafe {
        ReplaceFileW(
            target.as_ptr(),
            replacement.as_ptr(),
            saved.as_ptr(),
            0,
            null(),
            null(),
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(1177) || backup.try_exists().unwrap_or(true) {
            staged.disable_cleanup(true);
            return Err(io::Error::other(format!(
                "{error} Проверьте предыдущий файл «{}» и подготовленную версию «{}».",
                folder::display(&backup),
                folder::display(&staged)
            )));
        }
        let _ = std::fs::remove_dir(dir);
        return Err(error);
    }
    staged.disable_cleanup(true);
    retire_backup(&backup, &info, original).map_err(|error| {
        io::Error::other(format!(
            "{error} Ваша версия записана в «{}». Предыдущий файл сохранён в «{}». Сравните их перед продолжением.",
            folder::display(path), folder::display(&backup)
        ))
    })?;
    drop(guard);
    let _ = std::fs::remove_dir(dir);
    Ok(())
}

pub(in crate::markdown) fn pick_new_path(suggestion: &Path) -> io::Result<Option<PathBuf>> {
    let mut file = vec![0u16; 32768];
    let name = wide(suggestion.file_name().unwrap_or_default());
    if name.len() <= file.len() {
        file[..name.len()].copy_from_slice(&name);
    }
    let folder = suggestion
        .parent()
        .filter(|d| d.is_absolute())
        .map(|d| wide(folder::display(d)));
    let filter = wide("Markdown (*.md, *.markdown)\0*.md;*.markdown\0");
    let title = wide("Сохранить заметку под новым именем");
    let ext = wide("md");
    // No OFN_OVERWRITEPROMPT: this operation can only publish a new file.
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: ext.as_ptr(),
        lpstrInitialDir: folder.as_ref().map_or(null(), |d| d.as_ptr()),
        Flags: OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_HIDEREADONLY | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    // SAFETY: the strings and writable output buffer live until the dialog closes.
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        // SAFETY: called immediately after GetSaveFileNameW on this thread.
        let code = unsafe { CommDlgExtendedError() };
        if code == 0 {
            return Ok(None);
        }
        return Err(io::Error::other(format!(
            "Не удалось выбрать имя файла (код {code})."
        )));
    }
    let len = file.iter().position(|v| *v == 0).unwrap_or(file.len());
    Ok(Some(PathBuf::from(OsString::from_wide(&file[..len]))))
}
