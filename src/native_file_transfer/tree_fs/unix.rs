use super::component;
use rustix::fs::{self, AtFlags, Mode, OFlags};
use std::{fs::File, io};

pub(in super::super) fn names(dir: &File) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| io::Error::other("non-UTF-8 filename"))?;
        if name != "." && name != ".." {
            names.push(component(name)?.to_owned())
        }
    }
    names.sort();
    Ok(names)
}
pub(in super::super) fn open_child(dir: &File, name: &str) -> io::Result<File> {
    Ok(fs::openat(
        dir,
        component(name)?,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}
pub(in super::super) fn open_staging(dir: &File, name: &str) -> io::Result<File> {
    Ok(fs::openat(dir, component(name)?, OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?.into())
}
pub(in super::super) fn open_partial(dir: &File, name: &str) -> io::Result<File> {
    Ok(fs::openat(dir, component(name)?, OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())?.into())
}
pub(in super::super) fn create_dir(dir: &File, name: &str) -> io::Result<File> {
    let name = component(name)?;
    fs::mkdirat(dir, name, Mode::RWXU)?;
    Ok(fs::openat(
        dir,
        name,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}
pub(in super::super) fn create_file(dir: &File, name: &str) -> io::Result<File> {
    Ok(fs::openat(
        dir,
        component(name)?,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?
    .into())
}
pub(in super::super) fn remove(dir: &File, name: &str, is_dir: bool) -> io::Result<()> {
    Ok(fs::unlinkat(
        dir,
        component(name)?,
        if is_dir {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        },
    )?)
}
pub(in super::super) fn publish(
    parent: &File,
    _root: &File,
    temp: &str,
    name: &str,
) -> io::Result<()> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    return Ok(fs::renameat_with(
        parent,
        component(temp)?,
        parent,
        component(name)?,
        fs::RenameFlags::NOREPLACE,
    )?);
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "exclusive directory publication unavailable",
    ))
}
