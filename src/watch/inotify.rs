use std::{
    collections::BTreeSet,
    ffi::CString,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

pub struct Native {
    fd: OwnedFd,
    previous: BTreeSet<libc::c_int>,
    current: BTreeSet<libc::c_int>,
    failed: bool,
}

impl Native {
    pub const NAME: &str = "inotify";
    pub fn new() -> io::Result<Self> {
        // inotify_init1 returns a new descriptor owned by the caller.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            previous: BTreeSet::new(),
            current: BTreeSet::new(),
            failed: false,
        })
    }

    pub fn watch(&mut self, path: &Path, directory: bool) {
        if !directory {
            return;
        }
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        let mask = libc::IN_ATTRIB
            | libc::IN_CLOSE_WRITE
            | libc::IN_MODIFY
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE
            | libc::IN_MOVE_SELF
            | libc::IN_ONLYDIR;
        // path is NUL-terminated, and fd remains open throughout the call.
        let watch = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), path.as_ptr(), mask) };
        if watch >= 0 {
            self.current.insert(watch);
        } else if !matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOENT | libc::ENOTDIR)
        ) {
            self.failed = true;
        }
    }

    pub fn finish_scan(&mut self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("could not register all watch directories"));
        }
        for &watch in self.previous.difference(&self.current) {
            // A removed directory may have already invalidated its watch.
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), watch) };
        }
        self.previous = std::mem::take(&mut self.current);
        Ok(())
    }

    pub fn has_events(&mut self) -> io::Result<bool> {
        let mut buffer = [0u8; 8192];
        // The nonblocking descriptor fills at most buffer.len() writable bytes.
        let size = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if size >= 0 {
            return Ok(size > 0);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(false),
            _ => Err(error),
        }
    }
}
