use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
};

struct Vnode {
    _fd: OwnedFd,
    identity: (u64, u64),
}

pub struct Native {
    queue: OwnedFd,
    watches: BTreeMap<PathBuf, Vnode>,
    visited: BTreeSet<PathBuf>,
    failed: bool,
}

impl Native {
    pub const NAME: &str = "kqueue";

    pub fn new() -> io::Result<Self> {
        // kqueue returns a new descriptor owned by Rustmon.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(io::Error::last_os_error());
        }
        let queue = unsafe { OwnedFd::from_raw_fd(queue) };
        if unsafe { libc::fcntl(queue.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            queue,
            watches: BTreeMap::new(),
            visited: BTreeSet::new(),
            failed: false,
        })
    }

    pub fn watch(&mut self, path: &Path, _: bool) {
        let Ok(metadata) = fs::metadata(path) else {
            return;
        };
        self.visited.insert(path.to_owned());
        let identity = (metadata.dev(), metadata.ino());
        if self
            .watches
            .get(path)
            .is_some_and(|node| node.identity == identity)
        {
            return;
        }
        let Ok(raw_path) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        // O_EVTONLY acquires a vnode descriptor without requesting read access.
        let raw = unsafe { libc::open(raw_path.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
        if raw < 0 {
            self.failed |= path.exists();
            return;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let event = libc::kevent {
            ident: raw as libc::uintptr_t,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE
                | libc::NOTE_DELETE
                | libc::NOTE_EXTEND
                | libc::NOTE_ATTRIB
                | libc::NOTE_LINK
                | libc::NOTE_RENAME
                | libc::NOTE_REVOKE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // kevent reads exactly one initialized registration and writes no events.
        if unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        } < 0
        {
            self.failed = true;
        } else {
            self.watches
                .insert(path.to_owned(), Vnode { _fd: fd, identity });
        }
    }

    pub fn finish_scan(&mut self) -> io::Result<()> {
        self.watches.retain(|path, _| self.visited.contains(path));
        self.visited.clear();
        if self.failed {
            return Err(io::Error::other(
                "could not subscribe to all files and directories",
            ));
        }
        Ok(())
    }

    pub fn has_events(&mut self) -> io::Result<bool> {
        let mut events = [std::mem::MaybeUninit::<libc::kevent>::uninit(); 64];
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // kevent may initialize up to events.len() elements and returns immediately.
        let count = unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                std::ptr::null(),
                0,
                events.as_mut_ptr().cast(),
                events.len() as libc::c_int,
                &timeout,
            )
        };
        if count >= 0 {
            return Ok(count > 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(error)
        }
    }
}
