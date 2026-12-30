//! Win32 file publication. The owned temporary file for Save As
//! stays open with DELETE access, denying other writers/deleters throughout
//! validation and publication. Renaming by HANDLE avoids a path-replacement gap.
pub(crate) mod library;

use std::{
    fs::File,
    io, mem,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_DISPOSITION_INFO, FILE_RENAME_INFO, FileDispositionInfo, FileRenameInfo,
    SetFileInformationByHandle,
};

/// Unlike FILE_FLAG_DELETE_ON_CLOSE, this disposition can be revoked while
/// retaining the same open handle and its exclusion of writers and deleters.
pub(crate) fn delete_on_close(file: &File, delete: bool) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: delete };
    // SAFETY: this synchronous call borrows a live handle with DELETE access
    // and an initialized structure. It retains neither pointer nor handle.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            mem::size_of_val(&disposition) as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn publish(file: &File, output: &Path, delete_pending: bool) -> io::Result<()> {
    let name: Vec<u16> = output.as_os_str().encode_wide().collect();
    if !output.is_absolute() || name.contains(&0) || name.len() > 32_760 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid absolute publication path",
        ));
    }
    let offset = mem::offset_of!(FILE_RENAME_INFO, FileName);
    let length = offset + (name.len() + 1) * 2;
    // u64 storage guarantees alignment for FILE_RENAME_INFO on supported Windows
    // targets. Include the whole header and a trailing NUL in the owned buffer.
    const {
        assert!(mem::align_of::<FILE_RENAME_INFO>() <= mem::align_of::<u64>());
    }
    let mut buffer = vec![0_u64; length.max(mem::size_of::<FILE_RENAME_INFO>()).div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: buffer is aligned, initialized, and large enough for the header,
    // complete UTF-16 name and NUL. The file owns a live HANDLE for the entire
    // synchronous call. Windows does not retain the pointer. ReplaceIfExists=0,
    // null RootDirectory, and FileRenameInfo (not Ex) prohibit overwriting.
    unsafe {
        (*info).Anonymous.ReplaceIfExists = false;
        (*info).RootDirectory = std::ptr::null_mut();
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
            name.len(),
        );
    }
    // Keep crash cleanup armed through all preparation. Never publish a file
    // if we cannot cancel its deletion, even when the target is still absent.
    if delete_pending {
        delete_on_close(file, false)?;
    }
    // SAFETY: the initialized buffer above lives through this synchronous call.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            length as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
