use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::c_void,
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};

type Handle = *mut c_void;
const INVALID_HANDLE: Handle = -1isize as Handle;
const SIGNALED: u32 = 0;
const TIMEOUT: u32 = 258;
const CHANGES: u32 = 0x001 | 0x002 | 0x004 | 0x008 | 0x010 | 0x040;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FindFirstChangeNotificationW(path: *const u16, subtree: i32, notify_filter: u32) -> Handle;
    fn FindCloseChangeNotification(handle: Handle) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
}

struct Directory(Handle);

impl Drop for Directory {
    fn drop(&mut self) {
        // Change notifications have a dedicated close function.
        unsafe { FindCloseChangeNotification(self.0) };
    }
}

pub struct Native {
    watches: BTreeMap<PathBuf, Directory>,
    visited: BTreeSet<PathBuf>,
}

impl Native {
    pub const NAME: &str = "Windows change notifications";

    pub fn new() -> io::Result<Self> {
        Ok(Self {
            watches: BTreeMap::new(),
            visited: BTreeSet::new(),
        })
    }

    pub fn watch(&mut self, path: &Path, directory: bool) {
        if !directory {
            return;
        }
        self.visited.insert(path.to_owned());
        if self.watches.contains_key(path) {
            return;
        }
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return;
        }
        wide.push(0);
        // The path buffer remains live and NUL-terminated throughout the call.
        let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 0, CHANGES) };
        if handle != INVALID_HANDLE {
            self.watches.insert(path.to_owned(), Directory(handle));
        }
    }

    pub fn finish_scan(&mut self) -> io::Result<()> {
        self.watches.retain(|path, _| self.visited.contains(path));
        let missing = self
            .visited
            .iter()
            .any(|path| path.is_dir() && !self.watches.contains_key(path));
        self.visited.clear();
        if missing {
            return Err(io::Error::other(
                "could not subscribe to all watch directories",
            ));
        }
        Ok(())
    }

    pub fn has_events(&mut self) -> io::Result<bool> {
        let mut changed = false;
        let mut invalid = false;
        self.watches.retain(|_, directory| {
            // A zero timeout checks the notification without blocking the supervisor.
            match unsafe { WaitForSingleObject(directory.0, 0) } {
                TIMEOUT => true,
                SIGNALED => {
                    changed = true;
                    // Reopen on the next scan. A notification may represent replacement
                    // of the watched directory itself.
                    false
                }
                _ => {
                    invalid = true;
                    false
                }
            }
        });
        if invalid {
            return Err(io::Error::last_os_error());
        }
        Ok(changed)
    }
}
