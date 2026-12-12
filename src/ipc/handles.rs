use super::Port;
use serde_json::Value;
use std::{
    fs::File,
    io::{self, Write},
    mem::{MaybeUninit, size_of},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{Arc, Mutex},
    thread,
};

#[derive(Clone)]
pub struct Writer {
    port: Port,
    fd: RawFd,
}

impl Writer {
    pub fn new(file: File) -> (Port, Self) {
        let fd = file.as_raw_fd();
        let port = Port::new(file, false);
        let writer = Self {
            port: port.clone(),
            fd,
        };
        (port, writer)
    }

    pub fn frame(&self, frame: &[u8], handle: Option<&OwnedFd>) -> io::Result<()> {
        // All writes, including plain JSON writes via Port, share the same lock.
        let mut writer = self
            .port
            .writer
            .lock()
            .map_err(|_| io::Error::other("IPC writer lock poisoned"))?;
        let Some(handle) = handle else {
            return writer.write_all(frame);
        };
        let mut control = [0usize; 8];
        let mut data = libc::iovec {
            iov_base: frame.as_ptr().cast_mut().cast(),
            iov_len: frame.len(),
        };
        // msghdr's unused fields must be null/zero.
        let mut message = unsafe { MaybeUninit::<libc::msghdr>::zeroed().assume_init() };
        message.msg_iov = &mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as _) } as _;
        // The control array is aligned for cmsghdr and has space for one descriptor.
        let count = unsafe {
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as _) as _;
            libc::CMSG_DATA(header)
                .cast::<RawFd>()
                .write_unaligned(handle.as_raw_fd());
            libc::sendmsg(self.fd, &message, 0)
        };
        if count <= 0 {
            return Err(io::Error::last_os_error());
        }
        writer.write_all(&frame[count as usize..])
    }
}

pub struct Frame {
    pub bytes: Vec<u8>,
    pub value: Value,
    pub handle: Option<OwnedFd>,
}

impl Frame {
    pub fn internal(&self) -> bool {
        self.value["cmd"]
            .as_str()
            .is_some_and(|name| name.starts_with("NODE_"))
    }
}

pub struct Reader {
    file: File,
    data: Vec<u8>,
    cursor: usize,
    handles: std::collections::VecDeque<OwnedFd>,
}

impl Reader {
    pub fn new(file: File) -> Self {
        Self {
            file,
            data: Vec::new(),
            cursor: 0,
            handles: Default::default(),
        }
    }

    pub fn next_frame(&mut self) -> io::Result<Option<Frame>> {
        loop {
            if let Some(end) = self.data[self.cursor..]
                .iter()
                .position(|&byte| byte == b'\n')
            {
                let end = self.cursor + end + 1;
                let bytes = self.data[self.cursor..end].to_owned();
                self.cursor = end;
                if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                    let handle = if value["cmd"] == "NODE_HANDLE" {
                        self.handles.pop_front()
                    } else {
                        None
                    };
                    return Ok(Some(Frame {
                        bytes,
                        value,
                        handle,
                    }));
                }
                continue;
            }
            self.data.drain(..self.cursor);
            self.cursor = 0;
            if self.read_chunk()? == 0 {
                return Ok(None);
            }
        }
    }

    fn read_chunk(&mut self) -> io::Result<usize> {
        let mut bytes = [0u8; 8192];
        let mut control = [0usize; 16];
        let mut data = libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: bytes.len(),
        };
        let mut message = unsafe { MaybeUninit::<libc::msghdr>::zeroed().assume_init() };
        message.msg_iov = &mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of::<[usize; 16]>() as _;
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_CMSG_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = 0;
        // recvmsg only writes into the initialized iovec/control ranges above.
        let count = loop {
            let count = unsafe { libc::recvmsg(self.file.as_raw_fd(), &mut message, flags) };
            if count >= 0 {
                break count as usize;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        };
        // These headers and lengths were filled by the kernel.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                if (*header).cmsg_level == libc::SOL_SOCKET
                    && (*header).cmsg_type == libc::SCM_RIGHTS
                {
                    let payload = ((*header).cmsg_len as usize)
                        .saturating_sub(libc::CMSG_LEN(0) as usize)
                        / size_of::<RawFd>();
                    let fds = libc::CMSG_DATA(header).cast::<RawFd>();
                    for offset in 0..payload {
                        let raw = fds.add(offset).read_unaligned();
                        let fd = OwnedFd::from_raw_fd(raw);
                        #[cfg(not(target_os = "linux"))]
                        if libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                            continue;
                        }
                        if self.handles.len() < 16 {
                            self.handles.push_back(fd);
                        }
                    }
                }
                header = libc::CMSG_NXTHDR(&message, header);
            }
        }
        self.data.extend_from_slice(&bytes[..count]);
        Ok(count)
    }
}

#[derive(Clone)]
pub struct Relay {
    parent: Writer,
    app: Arc<Mutex<Option<Writer>>>,
}

impl Relay {
    pub fn start(file: File) -> io::Result<Self> {
        let reader = Reader::new(file.try_clone()?);
        let (_, parent) = Writer::new(file);
        let relay = Self::new(parent);
        let route = relay.clone();
        thread::spawn(move || route.read_parent(reader));
        Ok(relay)
    }

    pub fn new(parent: Writer) -> Self {
        Self {
            parent,
            app: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_app(&self, app: Option<Writer>) {
        if let Ok(mut destination) = self.app.lock() {
            *destination = app;
        }
    }

    pub fn app_frame(&self, frame: &Frame) {
        let _ = self.parent.frame(&frame.bytes, frame.handle.as_ref());
    }

    pub fn parent_frame(&self, frame: &Frame) {
        let app = self
            .app
            .lock()
            .ok()
            .and_then(|destination| destination.clone());
        if let Some(app) = app
            && app.frame(&frame.bytes, frame.handle.as_ref()).is_ok()
        {
            return;
        }
        if frame.handle.is_some() {
            // Release Node's handle-send queue if the supervised app exited.
            self.parent
                .port
                .write(&serde_json::json!({ "cmd": "NODE_HANDLE_ACK" }));
        }
    }

    fn read_parent(&self, mut reader: Reader) {
        while let Ok(Some(frame)) = reader.next_frame() {
            self.parent_frame(&frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::OwnedFd, unix::net::UnixStream};

    #[test]
    fn transfers_a_descriptor_and_preserves_the_json_frame() {
        let (left, right) = UnixStream::pair().unwrap();
        let mut reader = Reader::new(File::from(OwnedFd::from(left)));
        let (_, writer) = Writer::new(File::from(OwnedFd::from(right)));
        let (fd, mut peer) = UnixStream::pair().unwrap();
        let fd: OwnedFd = fd.into();
        writer
            .frame(b"{\"cmd\":\"NODE_HANDLE\",\"msg\":1}\n", Some(&fd))
            .unwrap();
        let frame = reader.next_frame().unwrap().unwrap();
        assert!(frame.internal());
        assert_eq!(frame.value["msg"], 1);
        let mut received = File::from(frame.handle.unwrap());
        received.write_all(b"relayed").unwrap();
        let mut result = [0; 7];
        std::io::Read::read_exact(&mut peer, &mut result).unwrap();
        assert_eq!(&result, b"relayed");
    }
}
