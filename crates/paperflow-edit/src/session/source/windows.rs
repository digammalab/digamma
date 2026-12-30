//! A level-2 oplock is invalidated on writes, with no acknowledgement
//! required. It does not keep a writer waiting for the UI or the worker.
//! Only the separate cache handle carries an asynchronous request.
use std::{
    cell::UnsafeCell,
    fs::File,
    io,
    mem::size_of,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, Prefix},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_IO_INCOMPLETE, ERROR_IO_PENDING},
    Storage::FileSystem::{
        FILE_FLAG_OVERLAPPED, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FileIdInfo, GetDriveTypeW,
        GetFileInformationByHandleEx, SYNCHRONIZE,
    },
    System::{
        IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED},
        Ioctl::FSCTL_REQUEST_OPLOCK_LEVEL_2,
    },
};

type Id = (u64, [u8; 16]);

// Level-2 oplocks must not be requested directly from network redirectors.
// Resolve junctions first; exclude UNC names, mapped drives and data streams.
fn local_fixed(path: &Path) -> bool {
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    if path
        .file_name()
        .is_none_or(|name| name.as_encoded_bytes().contains(&b':'))
    {
        return false;
    }
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: root is a NUL-terminated drive root, live throughout the call.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
}

fn id(file: &File) -> Option<Id> {
    let mut i = FILE_ID_INFO::default();
    // SAFETY: the live file handle and output buffer last through the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            ptr::from_mut(&mut i).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    (ok != 0 && i.VolumeSerialNumber != 0 && i.FileId.Identifier != [0; 16])
        .then_some((i.VolumeSerialNumber, i.FileId.Identifier))
}

pub(super) struct Watch {
    file: File,
    identity: Id,
    request: Box<UnsafeCell<OVERLAPPED>>,
}

impl Watch {
    pub fn start(path: &Path, read: &File) -> Option<Self> {
        if !local_fixed(path) {
            return None;
        }
        // No exclusive share flags. This handle is never used for ordinary
        // reads or any other requests while the oplock is outstanding.
        let file = File::options()
            // GetOverlappedResult(wait=true) waits on the file handle.
            .access_mode(FILE_READ_ATTRIBUTES | SYNCHRONIZE)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)
            .ok()?;
        let identity = id(&file)?;
        if id(read)? != identity {
            return None;
        }
        let request = Box::new(UnsafeCell::new(OVERLAPPED::default()));
        // SAFETY: the request has a stable address until completion (Drop).
        // There are no input/output buffers. With one request on a dedicated
        // handle the file itself signals completion; no separate event needed.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_REQUEST_OPLOCK_LEVEL_2,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                request.get(),
            )
        };
        if ok != 0 || io::Error::last_os_error().raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return None;
        }
        Some(Self {
            file,
            identity,
            request,
        })
    }

    pub fn pending(&self) -> bool {
        let mut bytes = 0;
        // SAFETY: only the OS accesses the contents of the live OVERLAPPED.
        let done = unsafe {
            GetOverlappedResult(self.file.as_raw_handle(), self.request.get(), &mut bytes, 0)
        };
        done == 0 && io::Error::last_os_error().raw_os_error() == Some(ERROR_IO_INCOMPLETE as i32)
    }

    pub fn valid_for(&self, path: &Path, current: &File) -> bool {
        // Rename/replacement need not break a level-2 oplock on the old file.
        local_fixed(path) && id(current) == Some(self.identity) && self.pending()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut bytes = 0;
        // SAFETY: CancelIoEx only requests cancellation. Drain the single
        // operation before freeing its stable storage. A break racing with
        // cancellation can complete the operation with a different status.
        unsafe {
            CancelIoEx(self.file.as_raw_handle(), self.request.get());
            while self.pending() {
                GetOverlappedResult(self.file.as_raw_handle(), self.request.get(), &mut bytes, 1);
            }
        }
    }
}
