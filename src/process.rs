#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

use crate::{
    config::{Cli, Launch, Settings},
    ipc::{Connection, Input, Port, bytes},
    watch::{Watcher, display_files},
};
use platform::{Group, INTERRUPT, KILL, Signal, TERMINATE, Terminal};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    io::{self, BufRead, IsTerminal, Write},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const TICK: Duration = Duration::from_millis(25);
const RESTART_GRACE: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
static SHUTDOWN: AtomicI32 = AtomicI32::new(0);
static RESTART: AtomicBool = AtomicBool::new(false);

pub fn supervise(
    settings: Settings,
    connection: Option<Connection>,
    mut cli: Cli,
    filters: bool,
) -> Result<i32, String> {
    let mut restart_signal = platform::parse_signal(&settings.signal)?;
    platform::install_signal_handlers(restart_signal)
        .map_err(|error| format!("installing signal handlers: {error}"))?;
    let mut watcher = Watcher::new(&settings)?;
    let (send, input) = mpsc::sync_channel(128);
    let port = connection
        .as_ref()
        .map(|connection| connection.port.clone());
    let capture = port.as_ref().is_some_and(|port| port.capture);
    #[cfg(unix)]
    let relay = connection
        .as_ref()
        .and_then(|connection| connection.relay.clone());
    let proxy_node = proxy_node_enabled(&settings);
    let input_key = Arc::new(Mutex::new(settings.restart_key.clone()));
    if !capture && (settings.stdin || proxy_node) {
        start_input(input_key.clone(), send.clone());
    }
    if let Some(connection) = connection {
        connection.listen(send);
    }
    let mut supervisor = Supervisor {
        terminal: Terminal::new(!settings.stdin && !capture),
        settings,
        app: None,
        hooks: Vec::new(),
        port,
        #[cfg(unix)]
        relay,
        stdin_closed: false,
    };
    supervisor.event("config:update", supervisor.settings.config_snapshot.clone());
    supervisor.hook("config:update", &[]);
    supervisor.announce_watch(&mut watcher);
    supervisor.log("log", format!("v{}", env!("CARGO_PKG_VERSION")));
    if let Some(files) = supervisor.settings.config_snapshot["loaded"].as_array() {
        for file in files.iter().filter_map(Value::as_str) {
            supervisor.log("detail", format!("reading config {file}"));
        }
    }
    if let Some(key) = &supervisor.settings.restart_key {
        supervisor.log("log", format!("to restart at any time, enter `{key}`"));
    }
    let extensions = if supervisor.settings.extensions.is_empty() {
        "(all)".into()
    } else {
        supervisor.settings.extensions.join(",")
    };
    supervisor.log(
        "log",
        format!(
            "watching {:?} ({}, extensions: {extensions})",
            supervisor.settings.watch,
            watcher.backend()
        ),
    );

    let mut deadline = None;
    let mut changed = BTreeSet::new();
    let mut unfiltered = BTreeSet::new();
    let mut filtering: Option<(u64, Vec<PathBuf>)> = None;
    let mut filter_id = 0u64;
    if !supervisor.settings.on_change_only && SHUTDOWN.load(Ordering::Relaxed) == 0 {
        supervisor.start()?;
    }

    loop {
        let signal = SHUTDOWN.load(Ordering::Relaxed);
        if signal != 0 {
            supervisor.quit(Some(128 + signal));
            return Ok(0);
        }
        let mut restart = RESTART.swap(false, Ordering::Relaxed);
        let mut files = Vec::new();
        for event in input.try_iter().take(128) {
            match event {
                Input::Restart => restart = true,
                Input::Quit(code) => {
                    supervisor.quit(code);
                    return Ok(0);
                }
                Input::Stdin(bytes) => {
                    if let Some(app) = &supervisor.app {
                        if let Some(proxy) = &app.proxy {
                            let _ = proxy.try_send(json!({ "type": "stdin", "data": bytes }));
                        } else if let Some(input) = &app.stdin {
                            let _ = input.try_send(bytes);
                        }
                    }
                }
                Input::Eof => {
                    supervisor.stdin_closed = true;
                    if let Some(app) = supervisor.app.as_mut() {
                        app.stdin = None;
                        if let Some(proxy) = &app.proxy {
                            let _ = proxy.try_send(json!({ "type": "stdin:eof" }));
                        }
                    }
                }
                Input::AppMessage(message) => {
                    if let Some(app) = &supervisor.app {
                        if let Some(proxy) = &app.proxy {
                            let _ = proxy.try_send(json!({ "type": "message", "data": message }));
                        } else if let Some(channel) = &app.channel {
                            channel.write(&message);
                        }
                    }
                }
                Input::AdvancedAppMessage(data) => {
                    if let Some(proxy) = supervisor.app.as_ref().and_then(|app| app.proxy.as_ref())
                    {
                        let _ = proxy.try_send(json!({ "type": "message:advanced", "data": data }));
                    }
                }
                Input::Reconfigure(patch) => {
                    let patch = patch.get("options").unwrap_or(&patch);
                    let mut candidate = cli.clone();
                    let prepared = (|| -> Result<_, String> {
                        if let Some(overrides) = patch.as_object() {
                            candidate.apply_overrides(overrides.clone())?;
                        }
                        let next = Settings::load(candidate.clone())?;
                        if next.command.is_none() {
                            return Err("configuration update requires an app command".into());
                        }
                        if !capture
                            && (next.stdin != supervisor.settings.stdin
                                || (cfg!(windows)
                                    && node_fork_enabled(&next)
                                        != node_fork_enabled(&supervisor.settings)))
                        {
                            return Err(
                                "changing how stdin is attached requires starting a new process"
                                    .into(),
                            );
                        }
                        let signal = platform::parse_signal(&next.signal)?;
                        let watch = Watcher::new(&next)?;
                        platform::install_signal_handlers(signal)
                            .map_err(|error| error.to_string())?;
                        Ok((next, watch, signal))
                    })();
                    match prepared {
                        Err(error) => supervisor.log("error", error),
                        Ok((next, next_watcher, signal)) => {
                            #[cfg(unix)]
                            if let Some(relay) = &supervisor.relay {
                                relay.set_app(None);
                            }
                            if let Some(mut app) = supervisor.app.take() {
                                app.stop(restart_signal, RESTART_GRACE, true);
                            }
                            if let Some(terminal) = &mut supervisor.terminal {
                                terminal.restore();
                            }
                            if let Ok(mut key) = input_key.lock() {
                                *key = next.restart_key.clone();
                            }
                            supervisor.settings = next;
                            watcher = next_watcher;
                            cli = candidate;
                            restart_signal = signal;
                            restart = false;
                            changed.clear();
                            unfiltered.clear();
                            filtering = None;
                            files.clear();
                            deadline = None;
                            supervisor.event(
                                "config:update",
                                supervisor.settings.config_snapshot.clone(),
                            );
                            supervisor.hook("config:update", &[]);
                            supervisor.announce_watch(&mut watcher);
                            if !supervisor.settings.on_change_only
                                && SHUTDOWN.load(Ordering::Relaxed) == 0
                            {
                                supervisor.start()?;
                            }
                        }
                    }
                }
                Input::Filtered(id, accepted) => {
                    if filtering
                        .as_ref()
                        .is_some_and(|(expected, _)| *expected == id)
                        && let Some((_, paths)) = filtering.take()
                    {
                        files.extend(accepted.into_iter().filter_map(|i| paths.get(i).cloned()));
                    }
                }
                Input::Event(name, data) => {
                    supervisor.event(&name, data);
                    supervisor.hook(&name, &[]);
                }
            }
        }
        supervisor.reap_hooks();
        if let Some(status) = supervisor.poll_app()? {
            let signal = platform::exit_signal(status);
            if status.success() {
                supervisor.event("exit", json!(status.code()));
                supervisor.hook("exit", &[]);
                supervisor.log("status", "app exited cleanly, waiting for file changes");
            } else if signal == Some(INTERRUPT) && supervisor.terminal.is_some() {
                supervisor.quit(Some(128 + INTERRUPT));
                return Ok(0);
            } else if signal == Some(restart_signal) {
                supervisor.event("exit", Value::Null);
                supervisor.hook("exit", &[]);
                restart = true;
            } else {
                supervisor.event("crash", Value::Null);
                supervisor.hook("crash", &[]);
                supervisor.log(
                    "fail",
                    format!("app crashed ({status}), waiting for file changes"),
                );
                if supervisor.settings.exit_crash {
                    supervisor.quit(None);
                    return Ok(status.code().unwrap_or_else(|| 128 + signal.unwrap_or(0)));
                }
            }
        }

        if filters && capture {
            unfiltered.extend(watcher.changes()?);
            if filtering.is_none() && !unfiltered.is_empty() {
                filter_id = filter_id.wrapping_add(1);
                let paths: Vec<_> = std::mem::take(&mut unfiltered).into_iter().collect();
                supervisor.event("watch:filter", json!({
                    "id": filter_id,
                    "paths": paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>(),
                }));
                filtering = Some((filter_id, paths));
            }
        } else {
            files.extend(watcher.changes()?);
        }
        if !files.is_empty() {
            let count = files.len();
            changed.extend(files);
            supervisor.log(
                "detail",
                format!("changes after filters (before/after): {count}/{count}"),
            );
            deadline = Some(Instant::now() + supervisor.settings.delay);
        }
        if restart || deadline.is_some_and(|time| Instant::now() >= time) {
            deadline = None;
            supervisor.restart(restart_signal, &changed)?;
            changed.clear();
        }
        if !supervisor.settings.persistent && supervisor.app.is_none() && deadline.is_none() {
            supervisor.quit(None);
            return Ok(0);
        }
        thread::sleep(TICK);
    }
}

fn start_input(key: Arc<Mutex<Option<String>>>, tx: mpsc::SyncSender<Input>) {
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut bytes = Vec::new();
        while stdin
            .read_until(b'\n', &mut bytes)
            .is_ok_and(|count| count > 0)
        {
            let is_restart = key.lock().is_ok_and(|key| {
                key.as_deref()
                    .is_some_and(|key| String::from_utf8_lossy(&bytes).trim().to_lowercase() == key)
            });
            let event = if is_restart {
                Input::Restart
            } else {
                Input::Stdin(std::mem::take(&mut bytes))
            };
            if tx.send(event).is_err() {
                return;
            }
            bytes.clear();
        }
        let _ = tx.send(Input::Eof);
    });
}

struct Supervisor {
    settings: Settings,
    app: Option<ChildGroup>,
    hooks: Vec<ChildGroup>,
    terminal: Option<Terminal>,
    port: Option<Port>,
    #[cfg(unix)]
    relay: Option<crate::ipc::handles::Relay>,
    stdin_closed: bool,
}

impl Supervisor {
    fn event(&self, name: &str, data: Value) {
        if let Some(port) = &self.port {
            port.event(name, data);
        }
    }

    fn announce_watch(&self, watcher: &mut Watcher) {
        for file in std::mem::take(&mut watcher.initial_files) {
            self.event("watching", json!(file.to_string_lossy()));
        }
        self.event("watch:ready", Value::Null);
    }

    fn capture(&self) -> bool {
        self.port.as_ref().is_some_and(|port| port.capture)
    }

    fn log(&self, kind: &str, message: impl std::fmt::Display) {
        if self.settings.quiet || (kind == "detail" && !self.settings.verbose) {
            return;
        }
        let message = message.to_string();
        let text = format!("[rustmon] {message}");
        let code = if matches!(kind, "error" | "fail") {
            31
        } else {
            32
        };
        let colour = if self.settings.colours {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.clone()
        };
        self.event(
            "log",
            json!({ "type": kind, "message": message, "colour": colour }),
        );
        if !self.capture() {
            eprintln!(
                "{}",
                if io::stderr().is_terminal() {
                    colour
                } else {
                    text
                }
            );
        }
    }

    fn start(&mut self) -> Result<(), String> {
        let launch = self
            .settings
            .command
            .as_ref()
            .expect("a command was resolved");
        self.log(
            "status",
            format!("starting {:?} {:?}", launch.program, launch.args),
        );
        let proxy = proxy_node_enabled(&self.settings);
        let mut command = if proxy {
            let mut command = Command::new(resolve_program(&launch.program, &self.settings));
            command
                .arg("-e")
                .arg(include_str!("process/node-fork.cjs"))
                .arg("--")
                .args(&launch.args);
            if self.settings.advanced_ipc {
                command.env("RUSTMON_NODE_SERIALIZATION", "advanced");
            }
            command
        } else {
            build_command(launch, &self.settings)?
        };
        command
            .env_remove("NODE_CHANNEL_FD")
            .env_remove("NODE_CHANNEL_SERIALIZATION_MODE");
        if self.settings.stdin || self.capture() {
            command.stdin(if self.stdin_closed {
                Stdio::null()
            } else {
                Stdio::piped()
            });
        }
        self.configure_output(&mut command);
        if proxy {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
        }
        #[cfg(unix)]
        let node_channel = if !proxy && node_fork_enabled(&self.settings) {
            Some(
                crate::ipc::node_child(&mut command)
                    .map_err(|error| format!("opening Node IPC: {error}"))?,
            )
        } else {
            None
        };
        let mut app = self
            .spawn(command)
            .map_err(|error| format!("could not start {:?}: {error}", launch.program))?;
        let id = app.child.id();
        if let Some(terminal) = &mut self.terminal {
            terminal.foreground(id);
        }
        if !proxy {
            app.stdin = app.child.stdin.take().map(|mut pipe| {
                let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(32);
                thread::spawn(move || {
                    for data in rx {
                        if pipe.write_all(&data).is_err() {
                            break;
                        }
                    }
                });
                tx
            });
        }
        #[cfg(unix)]
        if let Some((channel, reader, wire)) = node_channel {
            let port = self.port.clone();
            let relay = self.relay.clone();
            if let Some(relay) = &relay {
                relay.set_app(Some(wire));
            }
            app.channel = Some(channel);
            thread::spawn(move || {
                if let Some(relay) = &relay {
                    let mut reader = crate::ipc::handles::Reader::new(reader);
                    while let Ok(Some(frame)) = reader.next_frame() {
                        if frame.internal() {
                            relay.app_frame(&frame);
                        } else if let Some(port) = &port {
                            port.event("message", frame.value);
                        }
                    }
                } else {
                    for line in io::BufReader::new(reader).lines().map_while(Result::ok) {
                        if let Some(port) = &port
                            && let Ok(message) = serde_json::from_str::<Value>(&line)
                            && !message["cmd"]
                                .as_str()
                                .is_some_and(|cmd| cmd.starts_with("NODE_"))
                        {
                            port.event("message", message);
                        }
                    }
                }
            });
        }
        self.settings.config_snapshot["run"] = json!(true);
        self.settings.config_snapshot["lastStarted"] = json!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64
        );
        self.event(
            "start",
            json!({ "pid": id, "config": self.settings.config_snapshot }),
        );
        if self.capture() && !self.settings.stdout {
            self.event("readable", json!({ "pid": id }));
        }
        if proxy {
            let port = self.port.clone().filter(|port| port.capture);
            app.start_proxy(id, port, self.settings.stdout, self.stdin_closed);
        } else {
            self.capture_output(&mut app, Some(id));
        }
        self.app = Some(app);
        self.hook("start", &[]);
        Ok(())
    }

    fn configure_output(&self, command: &mut Command) {
        if self.capture() {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
        } else if !self.settings.stdout {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }

    fn capture_output(&self, app: &mut ChildGroup, id: Option<u32>) {
        if let Some(port) = self.port.as_ref().filter(|port| port.capture) {
            if let Some(stdout) = app.child.stdout.take() {
                port.output("stdout", stdout, id);
            }
            if let Some(stderr) = app.child.stderr.take() {
                port.output("stderr", stderr, id);
            }
        }
    }

    fn spawn(&self, mut command: Command) -> io::Result<ChildGroup> {
        let path = if cfg!(windows) {
            self.settings
                .env
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value)
        } else {
            self.settings.env.get("PATH")
        };
        let path = path
            .map(OsString::from)
            .or_else(|| env::var_os("PATH"))
            .unwrap_or_default();
        let local_bin = self.settings.cwd.join("node_modules").join(".bin");
        if let Ok(path) = env::join_paths([local_bin].into_iter().chain(env::split_paths(&path))) {
            command.env("PATH", path);
        }
        command.current_dir(&self.settings.cwd);
        for (key, value) in &self.settings.env {
            if !key.eq_ignore_ascii_case("PATH")
                && !key.to_ascii_uppercase().starts_with("RUSTMON_TEMPLATE_")
                && !key.to_ascii_uppercase().starts_with("RUSTMON_SHELL_ARG_")
            {
                command.env(key, value);
            }
        }
        let (child, group) = Group::spawn(command)?;
        Ok(ChildGroup {
            child,
            group,
            armed: true,
            stdin: None,
            channel: None,
            proxy: None,
        })
    }

    fn poll_app(&mut self) -> Result<Option<ExitStatus>, String> {
        let status = match &mut self.app {
            Some(app) => app
                .child
                .try_wait()
                .map_err(|error| format!("waiting for app: {error}"))?,
            None => None,
        };
        if status.is_some() {
            #[cfg(unix)]
            if let Some(relay) = &self.relay {
                relay.set_app(None);
            }
            self.app = None;
            if let Some(terminal) = &mut self.terminal {
                terminal.restore();
            }
        }
        Ok(status)
    }

    fn restart(&mut self, signal: Signal, changed: &BTreeSet<PathBuf>) -> Result<(), String> {
        if !changed.is_empty() {
            self.log(
                "detail",
                format!(
                    "changed files: {}",
                    display_files(&self.settings.cwd, changed)
                ),
            );
        }
        self.log("status", "restarting");
        #[cfg(unix)]
        if let Some(relay) = &self.relay {
            relay.set_app(None);
        }
        if let Some(mut app) = self.app.take() {
            app.stop(signal, RESTART_GRACE, true);
        }
        if let Some(terminal) = &mut self.terminal {
            terminal.restore();
        }
        if SHUTDOWN.load(Ordering::Relaxed) == 0 {
            let files: Vec<_> = changed
                .iter()
                .map(|path| path.as_os_str().to_owned())
                .collect();
            self.event(
                "restart",
                json!(
                    files
                        .iter()
                        .map(|path| path.to_string_lossy())
                        .collect::<Vec<_>>()
                ),
            );
            self.hook("restart", &files);
            self.start()?;
        }
        Ok(())
    }

    fn spawn_hook(&self, hook: &str, paths: &[OsString]) -> Result<Option<ChildGroup>, String> {
        let Some(template) = self.settings.events.get(hook) else {
            return Ok(None);
        };
        let mut command = shell_command(OsStr::new(template), &[])?;
        #[cfg(unix)]
        command.arg("rustmon").args(paths);
        command
            .stdin(Stdio::null())
            .env("FILENAME", paths.join(OsStr::new(" ")))
            .env_remove("NODE_CHANNEL_FD")
            .env_remove("NODE_CHANNEL_SERIALIZATION_MODE");
        self.configure_output(&mut command);
        let mut child = self
            .spawn(command)
            .map_err(|error| format!("could not run {hook} hook: {error}"))?;
        self.capture_output(&mut child, None);
        Ok(Some(child))
    }

    fn hook(&mut self, name: &str, paths: &[OsString]) {
        match self.spawn_hook(name, paths) {
            Ok(Some(child)) => self.hooks.push(child),
            Ok(None) => {}
            Err(error) => self.log("error", error),
        }
    }

    fn reap_hooks(&mut self) {
        self.hooks
            .retain_mut(|hook| matches!(hook.child.try_wait(), Ok(None)));
    }

    fn quit(&mut self, code: Option<i32>) {
        #[cfg(unix)]
        if let Some(relay) = &self.relay {
            relay.set_app(None);
        }
        if let Some(mut app) = self.app.take() {
            app.stop(TERMINATE, SHUTDOWN_GRACE, false);
        }
        if let Some(terminal) = &mut self.terminal {
            terminal.restore();
        }
        match self.spawn_hook("quit", &[]) {
            Ok(Some(mut hook)) => hook.wait(SHUTDOWN_GRACE, false),
            Ok(None) => {}
            Err(error) => self.log("error", error),
        }
        self.settings.config_snapshot["run"] = json!(false);
        self.event("quit", json!(code));
    }
}

fn proxy_node_enabled(settings: &Settings) -> bool {
    (cfg!(windows) || settings.advanced_ipc) && node_fork_enabled(settings)
}

fn node_fork_enabled(settings: &Settings) -> bool {
    !settings.spawn
        && settings.command.as_ref().is_some_and(|launch| {
            launch.program == "node"
                && !launch.shell
                && launch.args.first().is_some_and(|arg| {
                    arg != "inspect" && !arg.as_encoded_bytes().starts_with(b"-")
                })
                && !settings
                    .cwd
                    .join("node_modules/.bin")
                    .join(if cfg!(windows) { "node.exe" } else { "node" })
                    .is_file()
        })
}

fn build_command(launch: &Launch, settings: &Settings) -> Result<Command, String> {
    #[cfg(windows)]
    if launch.shell {
        let (command, args) = launch.args.split_first().ok_or("missing shell command")?;
        let mut command = shell_command(command, args)?;
        command.envs(launch.shell_env.iter().map(|(key, value)| (key, value)));
        return Ok(command);
    }
    let mut command = Command::new(resolve_program(&launch.program, settings));
    command.args(&launch.args);
    Ok(command)
}

#[cfg(unix)]
fn resolve_program(program: &OsStr, _: &Settings) -> OsString {
    program.to_owned()
}

#[cfg(windows)]
fn resolve_program(program: &OsStr, settings: &Settings) -> OsString {
    use std::path::Path;
    let local = settings.cwd.join("node_modules").join(".bin");
    let get_env = |name: &str| {
        settings
            .env
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| OsString::from(value))
            .or_else(|| env::var_os(name))
    };
    let path = get_env("PATH").unwrap_or_default();
    let extensions = get_env("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
    let name = Path::new(program);
    let search = |candidate: PathBuf| {
        if candidate.is_file() {
            return Some(candidate);
        }
        if candidate.extension().is_some() {
            return None;
        }
        extensions
            .to_string_lossy()
            .split(';')
            .filter(|ext| ext.starts_with('.'))
            .map(|ext| candidate.with_extension(&ext[1..]))
            .find(|path| path.is_file())
    };
    let candidate = if name.components().count() > 1 || name.is_absolute() {
        search(settings.cwd.join(name))
    } else {
        [local, settings.cwd.clone()]
            .into_iter()
            .chain(env::split_paths(&path))
            .find_map(|dir| search(settings.cwd.join(dir).join(name)))
    };
    candidate.map_or_else(|| program.to_owned(), PathBuf::into_os_string)
}

#[cfg(unix)]
fn shell_command(template: &OsStr, _: &[OsString]) -> Result<Command, String> {
    let mut command = Command::new("sh");
    command.arg("-c").arg(template);
    Ok(command)
}

#[cfg(windows)]
fn shell_command(template: &OsStr, args: &[OsString]) -> Result<Command, String> {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into()));
    let template = template.to_string_lossy();
    let mut line = format!("\"{template}");
    for (index, argument) in args.iter().enumerate() {
        let value = argument.to_string_lossy();
        if value.contains(['"', '\r', '\n']) {
            return Err(
                "Windows shell arguments cannot contain quotes or line breaks; use an exec array"
                    .into(),
            );
        }
        // Values are expanded once inside a quoted cmd word with delayed expansion off.
        let name = format!("RUSTMON_SHELL_ARG_{index}");
        command.env(&name, argument);
        line.push_str(&format!(" \"%{name}%\""));
    }
    line.push('"');
    command.args(["/d", "/v:off", "/s", "/c"]).raw_arg(line);
    Ok(command)
}

struct ChildGroup {
    child: Child,
    group: Group,
    armed: bool,
    stdin: Option<mpsc::SyncSender<Vec<u8>>>,
    channel: Option<Port>,
    proxy: Option<mpsc::SyncSender<Value>>,
}

impl ChildGroup {
    fn start_proxy(&mut self, id: u32, port: Option<Port>, output: bool, stdin_closed: bool) {
        if let Some(stdin) = self.child.stdin.take() {
            let pipe = Port::new(stdin, false);
            let (tx, rx) = mpsc::sync_channel::<Value>(32);
            if stdin_closed {
                let _ = tx.try_send(json!({ "type": "stdin:eof" }));
            }
            thread::spawn(move || {
                for frame in rx {
                    pipe.write(&frame);
                }
            });
            self.proxy = Some(tx);
        }
        if let Some(stdout) = self.child.stdout.take() {
            thread::spawn(move || {
                for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                    let Ok(mut frame) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if let Some(port) = &port {
                        frame["id"] = json!(id);
                        port.write(&frame);
                    } else if output && let Some(data) = bytes(&frame["data"]) {
                        match frame["type"].as_str() {
                            Some("stdout") => {
                                let _ = io::stdout().write_all(&data);
                            }
                            Some("stderr") => {
                                let _ = io::stderr().write_all(&data);
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(port) = &port {
                    for stream in ["stdout", "stderr"] {
                        port.write(&json!({ "type": "stream:end", "data": stream, "id": id }));
                    }
                }
            });
        }
    }

    fn stop(&mut self, signal: Signal, grace: Duration, restarting: bool) {
        self.stdin = None;
        self.group.signal(signal, &mut self.child);
        self.wait(grace, restarting);
    }

    fn wait(&mut self, grace: Duration, restarting: bool) {
        let deadline = Instant::now() + grace;
        loop {
            if matches!(self.child.try_wait(), Ok(Some(_))) && !self.group.exists() {
                self.armed = false;
                return;
            }
            if Instant::now() >= deadline || (restarting && SHUTDOWN.load(Ordering::Relaxed) != 0) {
                break;
            }
            thread::sleep(TICK);
        }
        self.force_stop();
        self.armed = false;
    }

    fn force_stop(&mut self) {
        self.group.signal(KILL, &mut self.child);
        let _ = self.child.wait();
        let deadline = Instant::now() + Duration::from_millis(100);
        while self.group.exists() && Instant::now() < deadline {
            thread::sleep(TICK);
        }
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        if self.armed {
            self.force_stop();
        }
    }
}
