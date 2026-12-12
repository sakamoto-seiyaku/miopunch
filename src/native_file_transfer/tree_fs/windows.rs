//! Keep both ends of each filesystem operation relative to open directory handles.
use super::component;
use std::{
    fs::File,
    io,
    mem::{offset_of, size_of, size_of_val},
    os::windows::io::{AsRawHandle, FromRawHandle},
    ptr,
};
use windows_sys::{
    Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem as nt},
    Win32::{
        Foundation::{
            ERROR_NO_MORE_FILES, GENERIC_READ, GENERIC_WRITE, RtlNtStatusToDosError, UNICODE_STRING,
        },
        Storage::FileSystem::*,
        System::IO::IO_STATUS_BLOCK,
    },
};

fn result(status: i32) -> io::Result<()> {
    if status >= 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ))
    }
}
fn child(parent: &File, name: &str, access: u32, disposition: u32, kind: u32) -> io::Result<File> {
    let mut wide: Vec<_> = component(name)?.encode_utf16().collect();
    let len = u16::try_from(wide.len() * 2).map_err(io::Error::other)?;
    let name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: wide.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &name,
        Attributes: windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut handle = ptr::null_mut();
    let mut iosb = IO_STATUS_BLOCK::default();
    // The name is one component, relative to a live handle. Open the reparse
    // object itself so callers can reject it without following its target.
    result(unsafe {
        nt::NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE,
            &attributes,
            &mut iosb,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            disposition,
            kind | nt::FILE_SYNCHRONOUS_IO_NONALERT | nt::FILE_OPEN_REPARSE_POINT,
            ptr::null(),
            0,
        )
    })?;
    Ok(unsafe { File::from_raw_handle(handle) })
}
pub(crate) fn open_child(parent: &File, name: &str) -> io::Result<File> {
    child(parent, name, GENERIC_READ, nt::FILE_OPEN, 0)
}
/// Hold a read-only share of the same file for the duration of a clipboard
/// body read. Windows may defer last-write timestamps until writers close.
pub(crate) fn open_clipboard_reader(file: &File) -> io::Result<File> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    let handle = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub(in super::super) fn open_staging(parent: &File, name: &str) -> io::Result<File> {
    child(
        parent,
        name,
        GENERIC_READ | GENERIC_WRITE | DELETE,
        nt::FILE_OPEN,
        nt::FILE_DIRECTORY_FILE,
    )
}
pub(in super::super) fn open_partial(parent: &File, name: &str) -> io::Result<File> {
    child(
        parent,
        name,
        GENERIC_READ | GENERIC_WRITE,
        nt::FILE_OPEN,
        nt::FILE_NON_DIRECTORY_FILE,
    )
}
pub(in super::super) fn create_dir(parent: &File, name: &str) -> io::Result<File> {
    child(
        parent,
        name,
        GENERIC_READ | GENERIC_WRITE | DELETE,
        nt::FILE_CREATE,
        nt::FILE_DIRECTORY_FILE,
    )
}
pub(in super::super) fn create_file(parent: &File, name: &str) -> io::Result<File> {
    // GetFileInformationByHandle (file_identity and metadata) requires FILE_READ_ATTRIBUTES,
    // which NT's GENERIC_WRITE does not include; match open_partial with GENERIC_READ | GENERIC_WRITE.
    child(
        parent,
        name,
        GENERIC_READ | GENERIC_WRITE,
        nt::FILE_CREATE,
        nt::FILE_NON_DIRECTORY_FILE,
    )
}
pub(super) fn read_names(
    dir: &File,
    mut claim_entry: impl FnMut() -> io::Result<()>,
) -> io::Result<Vec<String>> {
    let mut buf = vec![0u64; 4096];
    let mut class = FileFullDirectoryRestartInfo;
    let mut names = Vec::new();
    loop {
        let capacity = size_of_val(buf.as_slice());
        // FILE_FULL_DIR_INFO records are 8-byte aligned, including their offsets.
        if unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle(),
                class,
                buf.as_mut_ptr().cast(),
                capacity as u32,
            )
        } == 0
        {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(err);
        }
        class = FileFullDirectoryInfo;
        let mut at = 0;
        loop {
            if at % 8 != 0 || at + size_of::<FILE_FULL_DIR_INFO>() > capacity {
                return Err(io::Error::other("invalid directory record"));
            }
            // Derive the trailing UTF-16 pointer from the full allocation, not
            // from a reference to the one-element FileName field.
            let record = unsafe {
                buf.as_ptr()
                    .cast::<u8>()
                    .add(at)
                    .cast::<FILE_FULL_DIR_INFO>()
            };
            let len = unsafe { ptr::addr_of!((*record).FileNameLength).read() } as usize;
            if len % 2 != 0 || at + offset_of!(FILE_FULL_DIR_INFO, FileName) + len > capacity {
                return Err(io::Error::other("invalid directory name"));
            }
            let wide = unsafe {
                std::slice::from_raw_parts(ptr::addr_of!((*record).FileName).cast::<u16>(), len / 2)
            };
            const DOT: u16 = b'.' as u16;
            if !matches!(wide, [DOT] | [DOT, DOT]) {
                claim_entry()?;
                let name = String::from_utf16(wide).map_err(io::Error::other)?;
                component(&name)?;
                names.push(name);
            }
            let next = unsafe { ptr::addr_of!((*record).NextEntryOffset).read() };
            if next == 0 {
                break;
            }
            at += next as usize;
        }
    }
    names.sort();
    Ok(names)
}
pub(in super::super) fn publish(
    parent: &File,
    root: &File,
    _temp: &str,
    name: &str,
) -> io::Result<()> {
    let wide: Vec<_> = component(name)?.encode_utf16().collect();
    let len = offset_of!(nt::FILE_RENAME_INFORMATION, FileName) + wide.len() * 2;
    let mut storage = vec![
        0u64;
        len.max(size_of::<nt::FILE_RENAME_INFORMATION>())
            .div_ceil(8)
    ];
    let info = storage.as_mut_ptr().cast::<nt::FILE_RENAME_INFORMATION>();
    let mut iosb = IO_STATUS_BLOCK::default();
    // A zero ReplaceIfExists flag makes the rename exclusive. The source and
    // destination parent are held handles; FileName contains only the basename.
    unsafe {
        (*info).RootDirectory = parent.as_raw_handle();
        (*info).FileNameLength = (wide.len() * 2) as u32;
        ptr::copy_nonoverlapping(
            wide.as_ptr(),
            ptr::addr_of_mut!((*info).FileName).cast(),
            wide.len(),
        );
        result(nt::NtSetInformationFile(
            root.as_raw_handle(),
            &mut iosb,
            info.cast(),
            len.max(size_of::<nt::FILE_RENAME_INFORMATION>()) as u32,
            nt::FileRenameInformation,
        ))
    }
}
pub(in super::super) fn remove(parent: &File, name: &str, is_dir: bool) -> io::Result<()> {
    let kind = if is_dir {
        nt::FILE_DIRECTORY_FILE
    } else {
        nt::FILE_NON_DIRECTORY_FILE
    };
    let file = child(parent, name, DELETE, nt::FILE_OPEN, kind)?;
    mark_for_removal(&file)
}
pub(in super::super) fn remove_owned(
    parent: &File,
    name: &str,
    is_dir: bool,
    expected: super::super::FileIdentity,
) -> io::Result<bool> {
    let file = child(parent, name, GENERIC_READ | DELETE, nt::FILE_OPEN, 0)?;
    if super::super::file_identity(&file)? != expected || file.metadata()?.is_dir() != is_dir {
        return Ok(false);
    }
    mark_for_removal(&file)?;
    Ok(true)
}
fn mark_for_removal(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
