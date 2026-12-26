//! The only local unsafe boundary in the edit crate. The owned temporary file
//! stays open with DELETE access, denying other writers/deleters throughout
//! validation and publication. Renaming by HANDLE avoids a path-replacement gap.
use std::{
    fs::File,
    io, mem,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_RENAME_INFO, FileRenameInfo, SetFileInformationByHandle,
};

pub(crate) fn publish(file: &File, output: &Path) -> io::Result<()> {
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
    let ok = unsafe {
        (*info).Anonymous.ReplaceIfExists = false;
        (*info).RootDirectory = std::ptr::null_mut();
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
            name.len(),
        );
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
