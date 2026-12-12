#[cfg(unix)]
pub mod handles;

use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    sync::{Arc, Mutex, mpsc::SyncSender},
    thread,
};

pub fn bytes(value: &Value) -> Option<Vec<u8>> {
    value
        .as_array()?
        .iter()
        .map(|byte| byte.as_u64().and_then(|n| u8::try_from(n).ok()))
        .collect()
}

pub enum Input {
    Restart,
    Quit(Option<i32>),
    Stdin(Vec<u8>),
    Eof,
    AppMessage(Value),
    AdvancedAppMessage(String),
    Reconfigure(Value),
    Filtered(u64, Vec<usize>),
    Event(String, Value),
}

#[derive(Clone)]
pub struct Port {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    pub capture: bool,
}

impl Port {
    pub fn new(writer: impl Write + Send + 'static, capture: bool) -> Self {
        Self {
            writer: Arc::new(Mutex::new(Box::new(writer))),
            capture,
        }
    }

    pub fn event(&self, name: &str, data: Value) {
        self.write(&json!({ "type": name, "data": data }));
    }

    pub fn write(&self, data: &Value) {
        if let Ok(mut frame) = serde_json::to_vec(data)
            && let Ok(mut writer) = self.writer.lock()
        {
            frame.push(b'\n');
            let _ = writer.write_all(&frame);
            let _ = writer.flush();
        }
    }

    pub fn output(&self, name: &'static str, stream: impl Read + Send + 'static, id: Option<u32>) {
        let port = self.clone();
        thread::spawn(move || {
            let mut stream = stream;
            let mut buffer = [0u8; 8192];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        port.write(&json!({ "type": name, "data": &buffer[..size], "id": id }));
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            if id.is_some() {
                port.write(&json!({ "type": "stream:end", "data": name, "id": id }));
            }
        });
    }
}

pub struct Connection {
    pub port: Port,
    reader: Reader,
    #[cfg(unix)]
    pub relay: Option<handles::Relay>,
}

enum Reader {
    Text(Box<dyn BufRead + Send>),
    #[cfg(unix)]
    Native(handles::Reader),
}

impl Reader {
    fn next_message(&mut self, #[cfg(unix)] relay: Option<&handles::Relay>) -> Option<Value> {
        loop {
            match self {
                Self::Text(reader) => {
                    let mut line = String::new();
                    if reader.read_line(&mut line).ok()? == 0 {
                        return None;
                    }
                    if let Ok(message) = serde_json::from_str(&line) {
                        return Some(message);
                    }
                }
                #[cfg(unix)]
                Self::Native(reader) => {
                    let frame = reader.next_frame().ok().flatten()?;
                    if frame.internal() {
                        if let Some(relay) = relay {
                            relay.parent_frame(&frame);
                        }
                    } else {
                        return Some(frame.value);
                    }
                }
            }
        }
    }
}

impl Connection {
    pub fn bridge() -> Result<(Self, Value), String> {
        let mut reader = BufReader::new(io::stdin());
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|err| err.to_string())?;
        let request = serde_json::from_str(&line).map_err(|err| format!("IPC startup: {err}"))?;
        Ok((
            Self {
                port: Port::new(io::stdout(), true),
                reader: Reader::Text(Box::new(reader)),
                #[cfg(unix)]
                relay: unix::node_socket().and_then(|file| handles::Relay::start(file).ok()),
            },
            request,
        ))
    }

    pub fn listen(mut self, input: SyncSender<Input>) {
        thread::spawn(move || {
            while let Some(message) = self.reader.next_message(
                #[cfg(unix)]
                self.relay.as_ref(),
            ) {
                let event = match message.as_str().or_else(|| message["type"].as_str()) {
                    Some("restart") => Input::Restart,
                    Some("quit") => Input::Quit(
                        message["data"]
                            .as_i64()
                            .and_then(|code| i32::try_from(code).ok()),
                    ),
                    Some("stdin") if self.port.capture => {
                        let Some(bytes) = bytes(&message["data"]) else {
                            continue;
                        };
                        Input::Stdin(bytes)
                    }
                    Some("stdin:eof") if self.port.capture => Input::Eof,
                    Some("message") => Input::AppMessage(message["data"].clone()),
                    Some("message:advanced") if self.port.capture => {
                        let Some(data) = message["data"].as_str() else {
                            continue;
                        };
                        Input::AdvancedAppMessage(data.to_owned())
                    }
                    Some("config:update") => Input::Reconfigure(message["data"].clone()),
                    Some("watch:filtered") if self.port.capture => {
                        let data = &message["data"];
                        let (Some(id), Some(accepted)) =
                            (data["id"].as_u64(), data["accepted"].as_array())
                        else {
                            continue;
                        };
                        let indices = accepted
                            .iter()
                            .filter_map(|index| {
                                index.as_u64().and_then(|n| usize::try_from(n).ok())
                            })
                            .collect();
                        Input::Filtered(id, indices)
                    }
                    Some(name) => Input::Event(name.into(), message["data"].clone()),
                    _ => continue,
                };
                if input.send(event).is_err() {
                    return;
                }
            }
            let _ = input.send(Input::Quit(None));
        });
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::{
        env,
        ffi::OsString,
        fs::File,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::{net::UnixStream, process::CommandExt},
        },
        process::Command,
    };

    pub fn advanced_parent(args: impl IntoIterator<Item = OsString>) -> Result<i32, String> {
        let native = env::current_exe().map_err(|error| error.to_string())?;
        let error = Command::new("node")
            .arg("-e")
            .arg(include_str!("ipc/advanced-parent.cjs"))
            .arg("--")
            .arg(native)
            .args(args)
            .exec();
        Err(format!("starting advanced Node IPC adapter: {error}"))
    }

    pub fn node_socket() -> Option<File> {
        let fd = env::var("NODE_CHANNEL_FD")
            .ok()?
            .parse::<libc::c_int>()
            .ok()?;
        if fd < 3 || env::var("NODE_CHANNEL_SERIALIZATION_MODE").is_ok_and(|mode| mode != "json") {
            return None;
        }
        // Check the inherited descriptor before taking ownership. libuv may use
        // a local socket for the Node IPC channel on Unix.
        let mut info = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd, info.as_mut_ptr()) } != 0 {
            return None;
        }
        let mode = unsafe { info.assume_init() }.st_mode & libc::S_IFMT;
        if !matches!(mode, libc::S_IFSOCK | libc::S_IFIFO) {
            return None;
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return None;
        }
        // Node passed ownership of this descriptor to the Rustmon process.
        Some(unsafe { File::from_raw_fd(fd) })
    }

    pub fn node_parent() -> Option<Connection> {
        let file = node_socket()?;
        let (port, writer) = handles::Writer::new(file.try_clone().ok()?);
        Some(Connection {
            port,
            reader: Reader::Native(handles::Reader::new(file)),
            relay: Some(handles::Relay::new(writer)),
        })
    }

    pub fn node_child(command: &mut Command) -> io::Result<(Port, File, handles::Writer)> {
        let (parent, child) = UnixStream::pair()?;
        command
            .env("NODE_CHANNEL_FD", "3")
            .env("NODE_CHANNEL_SERIALIZATION_MODE", "json");
        // Only async-signal-safe descriptor operations run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                let fd = child.as_raw_fd();
                if fd == 3 {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(fd, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let writer = parent.try_clone()?;
        let (port, wire) = handles::Writer::new(File::from(OwnedFd::from(writer)));
        Ok((port, File::from(OwnedFd::from(parent)), wire))
    }
}

#[cfg(unix)]
pub use unix::{advanced_parent, node_child, node_parent};

#[cfg(windows)]
pub fn node_parent() -> Option<Connection> {
    None
}
