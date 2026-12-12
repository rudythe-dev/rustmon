mod config;
mod ipc;
mod process;
mod watch;

use serde_json::{Value, json};
use std::{env, ffi::OsString, process::ExitCode};

const HELP: &str = "\
Usage: rustmon [options] [script] [-- application arguments]

  -w, --watch PATH         Watch a file, directory or glob (repeatable)
  -i, --ignore PATTERN     Ignore a path or glob (repeatable)
  -e, --ext LIST           Watch these comma-separated extensions
  -d, --delay TIME         Debounce changes (e.g. 250ms or 0.5s)
  -x, --exec COMMAND       Run the script with this command
      --cwd DIR            Set the working directory
      --config FILE        Read this configuration file
  -s, --signal SIGNAL      Signal the child on restart (default SIGUSR2)
  -L, --legacy-watch       Use polling
  -P, --polling-interval N Set the polling interval in milliseconds
  -I, --no-stdin           Pass stdin directly to the child
  -C, --on-change-only     Wait for a change before starting the child
      --exitcrash          Exit with the child's failure status
      --spawn              Launch Node without an app IPC channel
      --no-colors          Disable colour in terminal logs
      --no-update-notifier Disable the package update notice
  -q, --quiet              Suppress Rustmon's status messages
  -V, --verbose            Report which files triggered a restart
      --dump               Show resolved settings and exit
  -h, --help [TOPIC]       Show help. Use --help topics to list topics
  -v, --version            Show the version

Type rs and press Enter to restart.
";

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("[rustmon] {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<i32, String> {
    let mut args = env::args_os().skip(1).peekable();
    if args
        .peek()
        .is_some_and(|arg| arg == "--rustmon-ipc")
    {
        let (connection, request) = ipc::Connection::bridge()?;
        let port = connection.port.clone();
        let result = parse_request(&request).and_then(|cli| {
            dispatch(
                cli,
                Some(connection),
                request["resolve"].as_bool().unwrap_or(false),
                request["filters"].as_bool().unwrap_or(false),
            )
        });
        if let Err(error) = &result {
            port.event("error", json!(error));
        }
        return result;
    }
    #[cfg(unix)]
    if env::var("NODE_CHANNEL_SERIALIZATION_MODE").as_deref() == Ok("advanced")
        && env::var_os("NODE_CHANNEL_FD").is_some()
    {
        return ipc::advanced_parent(args);
    }
    dispatch(config::Cli::parse(args)?, ipc::node_parent(), false, false)
}

fn parse_request(request: &Value) -> Result<config::Cli, String> {
    if let Some(args) = request["argv"].as_array() {
        let args = args
            .iter()
            .map(|arg| {
                arg.as_str()
                    .map(OsString::from)
                    .ok_or("argv must contain strings")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut cli = config::Cli::parse(args)?;
        if let Some(overrides) = request["overrides"].as_object() {
            cli.apply_overrides(overrides.clone())?;
        }
        Ok(cli)
    } else {
        let settings = request["settings"]
            .as_object()
            .ok_or("IPC startup requires argv or settings")?;
        config::Cli::from_settings(settings.clone())
    }
}

fn dispatch(
    cli: config::Cli,
    connection: Option<ipc::Connection>,
    resolve: bool,
    filters: bool,
) -> Result<i32, String> {
    let output = |text: String| {
        if let Some(connection) = &connection
            && connection.port.capture
        {
            connection.port.event("stdout", json!(text.as_bytes()));
        } else {
            print!("{text}");
        }
    };
    if let Some(topic) = &cli.help {
        output(help(topic));
        return Ok(0);
    }
    if cli.version {
        output(format!("{}\n", env!("CARGO_PKG_VERSION")));
        return Ok(0);
    }
    let settings = config::Settings::load(cli.clone())?;
    if resolve {
        if let Some(connection) = connection {
            connection
                .port
                .event("config:update", settings.config_snapshot);
        }
        return Ok(0);
    }
    if settings.dump {
        output(settings.summary());
        return Ok(0);
    }
    if settings.command.is_none() {
        output(HELP.into());
        return Ok(0);
    }
    process::supervise(settings, connection, cli, filters)
}

fn help(topic: &str) -> String {
    let text = match topic {
        "" | "help" | "options" => HELP,
        "usage" => "Usage: rustmon [options] [script] [-- application arguments]\n",
        "topics" => {
            "\
Help topics:
  options    show all available rustmon options
  config     configuration files and supported keys
  usage      one-line usage
  authors    contributors to this project
  logo       <3
  whoami     I, AM, RUSTMON \\o/
"
        }
        "authors" => {
            "\
Rustmon is a Rust rewrite of nodemon (https://github.com/remy/nodemon),
whose design and behaviour it follows. Contributors:
  https://github.com/rudythe-dev/rustmon/graphs/contributors
"
        }
        "logo" => {
            "\
  _ __   ___   __| | ___ _ __ ___  _ __ ___
 | '_ \\ / _ \\ / _` |/ _ \\ '_ ` _ \\| '__/ __|
 | | | | (_) | (_| |  __/ | | | | | |  \\__ \\
 |_| |_|\\___/ \\__,_|\\___|_| |_| |_|_|  |___/
"
        }
        "whoami" => "I, AM, RUSTMON \\o/\n",
        "config" => {
            "\
Options extend the home configuration, then the project configuration, then the CLI.
Rustmon looks for rustmon.json, nodemon.json, rustmonConfig and
nodemonConfig in that order.
Use --config FILE to choose a project configuration explicitly.

Supported configuration includes watch, ignore, ignoreRoot, ext, delay (milliseconds),
exec, execMap, nodeArgs, execArgs, restartable, stdin, stdout, env and events.
Event hooks include start, restart, exit, crash, config:update and quit.
On restart, FILENAME contains the paths that triggered the change.
"
        }
        _ => return format!("No help for {topic:?}. Try rustmon --help topics.\n"),
    };
    text.into()
}
