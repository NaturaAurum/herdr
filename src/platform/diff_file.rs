//! Reads one untracked file of a review without trusting the path after selection.

use std::io;
use std::path::Path;

#[allow(dead_code)] // `Unsupported` is only built off Unix.
pub(crate) enum Untracked {
    Contents(Vec<u8>),
    TooLarge,
    /// Symlink, directory, device, FIFO or socket; never read.
    NotRegular(&'static str),
    /// This platform cannot guarantee a safe open.
    Unsupported,
}

/// Opens `rel` below `root` one component at a time with `O_NOFOLLOW`, so a
/// symlink swapped in at any level is refused, then checks the opened handle
/// is a regular file and reads at most `limit + 1` bytes.
#[cfg(unix)]
pub(crate) fn read_untracked(root: &Path, rel: &Path, limit: u64) -> io::Result<Untracked> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Component;

    fn open_at(dir: libc::c_int, name: &CString, flags: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: `name` is NUL-terminated and `dir` is a live directory fd.
        let fd = unsafe {
            libc::openat(
                dir,
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh descriptor that we own.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    let mut names = Vec::new();
    for part in rel.components() {
        match part {
            Component::Normal(n) => {
                names.push(CString::new(n.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?)
            }
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    let Some((last, parents)) = names.split_last() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let root = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    let mut dir = root.as_raw_fd();
    let mut held: Option<OwnedFd> = None;
    for name in parents {
        let next = open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY).map_err(changed)?;
        dir = next.as_raw_fd();
        held = Some(next);
    }
    // O_NONBLOCK keeps a FIFO from stalling the open; O_NOCTTY keeps a tty from being adopted.
    let fd = match open_at(
        dir,
        last,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY,
    ) {
        Ok(fd) => fd,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::EMLINK)) => {
            return Ok(Untracked::NotRegular("symbolic link"))
        }
        Err(e) => return Err(e),
    };
    drop(held);
    let file = std::fs::File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(Untracked::NotRegular(if meta.is_dir() {
            "directory (nested repository)"
        } else {
            "special file"
        }));
    }
    if meta.len() > limit {
        return Ok(Untracked::TooLarge);
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(limit + 1).read_to_end(&mut buf)?;
    Ok(if buf.len() as u64 > limit {
        Untracked::TooLarge
    } else {
        Untracked::Contents(buf)
    })
}

#[cfg(unix)]
fn changed(e: io::Error) -> io::Error {
    if matches!(
        e.raw_os_error(),
        Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK)
    ) {
        io::Error::other("a parent directory changed while reading")
    } else {
        e
    }
}

#[cfg(not(unix))]
pub(crate) fn read_untracked(_root: &Path, _rel: &Path, _limit: u64) -> io::Result<Untracked> {
    Ok(Untracked::Unsupported)
}
