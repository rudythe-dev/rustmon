use serde_json::{Map, Value, json};
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

type Object = Map<String, Value>;

pub const DEFAULT_IGNORES: &[&str] = &[
    "**/.git/**",
    "**/.nyc_output/**",
    "**/.sass-cache/**",
    "**/bower_components/**",
    "**/coverage/**",
    "**/node_modules/**",
];

#[derive(Clone, Default)]
pub struct Cli {
    pub help: Option<String>,
    pub version: bool,
    dump: bool,
    cwd: Option<PathBuf>,
    config: Option<PathBuf>,
    values: Object,
    positional: Vec<OsString>,
    boundary: Option<usize>,
    module_settings: bool,
}

impl Cli {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut result = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "--" {
                result.boundary = Some(result.positional.len());
                result.positional.extend(args);
                break;
            }
            let raw = arg.to_str().unwrap_or_default();
            let (flag, inline) = raw
                .split_once('=')
                .map_or((raw, None), |(a, b)| (a, Some(b)));
            let mut value = || {
                inline
                    .map(OsString::from)
                    .or_else(|| args.next())
                    .ok_or_else(|| format!("{flag} requires a value"))
            };
            match flag {
                "-h" | "-?" | "--help" => {
                    result.help = Some(
                        inline
                            .map(str::to_owned)
                            .or_else(|| args.next().map(|arg| arg.to_string_lossy().into_owned()))
                            .unwrap_or_default(),
                    );
                }
                "-v" | "--version" => result.version = true,
                "--dump" => result.dump = true,
                "--cwd" => result.cwd = Some(value()?.into()),
                "--config" => result.config = Some(value()?.into()),
                "-w" | "--watch" | "-i" | "--ignore" => {
                    let key = if matches!(flag, "-w" | "--watch") {
                        "watch"
                    } else {
                        "ignore"
                    };
                    let item = utf8(value()?, flag)?;
                    if let Value::Array(items) = result
                        .values
                        .entry(key)
                        .or_insert_with(|| Value::Array(Vec::new()))
                    {
                        items.push(Value::String(item));
                    }
                }
                "-d" | "--delay" => {
                    let delay = utf8(value()?, flag)?;
                    let (amount, multiplier) = if let Some(ms) = delay.strip_suffix("ms") {
                        (ms, 1.0)
                    } else {
                        (delay.strip_suffix('s').unwrap_or(&delay), 1000.0)
                    };
                    let milliseconds = amount
                        .parse::<f64>()
                        .ok()
                        .and_then(|n| serde_json::Number::from_f64(n * multiplier))
                        .ok_or_else(|| format!("invalid delay {delay:?}"))?;
                    result
                        .values
                        .insert("delay".into(), Value::Number(milliseconds));
                }
                "-P" | "--polling-interval" => {
                    let interval = utf8(value()?, flag)?;
                    let number = interval
                        .parse::<u64>()
                        .map_err(|_| format!("invalid polling interval {interval:?}"))?;
                    result
                        .values
                        .insert("pollingInterval".into(), Value::from(number));
                }
                "-x" | "--exec" | "-e" | "--ext" | "-s" | "--signal" => {
                    let key = match flag {
                        "-x" | "--exec" => "exec",
                        "-e" | "--ext" => "ext",
                        _ => "signal",
                    };
                    result
                        .values
                        .insert(key.into(), Value::String(utf8(value()?, flag)?));
                }
                "-I" | "--no-stdin" => result.boolean("stdin", false),
                "-C" | "--on-change-only" => result.boolean("runOnChangeOnly", true),
                "-L" | "--legacy-watch" => result.boolean("legacyWatch", true),
                "-q" | "--quiet" => result.boolean("quiet", true),
                "-V" | "--verbose" => result.boolean("verbose", true),
                "--exitcrash" => result.boolean("exitCrash", true),
                "--spawn" => result.boolean("spawn", true),
                "--no-update-notifier" => result.boolean("noUpdateNotifier", true),
                "--no-colors" | "--no-colours" => result.boolean("colours", false),
                "--js" => result.boolean("js", true),
                _ => result.positional.push(arg),
            }
        }
        Ok(result)
    }

    pub fn from_settings(mut values: Object) -> Result<Self, String> {
        let cwd = string(&values, "cwd")?.map(PathBuf::from);
        let config = string(&values, "configFile")?.map(PathBuf::from);
        let help = match values.remove("help") {
            Some(Value::Bool(true)) => Some(String::new()),
            Some(Value::String(topic)) => Some(topic),
            _ => None,
        };
        let version = boolean(&values, "version", false)?;
        let dump = boolean(&values, "dump", false)?;
        let position = values
            .remove("scriptPosition")
            .and_then(|n| n.as_u64())
            .and_then(|n| usize::try_from(n).ok());
        let positional = args_from(&values, "args")?;
        values.remove("args");
        let boundary = Some(position.unwrap_or(0).min(positional.len()));
        Ok(Self {
            help,
            version,
            dump,
            cwd,
            config,
            values,
            positional,
            boundary,
            module_settings: true,
        })
    }

    pub fn apply_overrides(&mut self, overrides: Object) -> Result<(), String> {
        if let Some(cwd) = string(&overrides, "cwd")? {
            self.cwd = Some(cwd.into());
        }
        if let Some(config) = string(&overrides, "configFile")? {
            self.config = Some(config.into());
        }
        merge(&mut self.values, overrides);
        Ok(())
    }

    fn boolean(&mut self, name: &str, value: bool) {
        self.values.insert(name.into(), Value::Bool(value));
    }
}

fn utf8(value: OsString, flag: &str) -> Result<String, String> {
    value
        .into_string()
        .map_err(|_| format!("{flag} requires valid UTF-8"))
}

#[derive(Debug)]
pub struct Launch {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub shell: bool,
    pub exec_options: Value,
    #[cfg(windows)]
    pub shell_env: Vec<(OsString, OsString)>,
}

pub struct Settings {
    pub cwd: PathBuf,
    pub command: Option<Launch>,
    pub watch: Vec<String>,
    pub ignore: Vec<String>,
    pub extensions: Vec<String>,
    pub delay: Duration,
    pub interval: Duration,
    pub polling: bool,
    pub stdin: bool,
    pub stdout: bool,
    pub colours: bool,
    pub spawn: bool,
    pub advanced_ipc: bool,
    pub watch_depth: Option<usize>,
    pub watch_cwd: PathBuf,
    pub disable_globbing: bool,
    pub persistent: bool,
    pub follow_symlinks: bool,
    pub write_stability: Duration,
    pub ignore_initial: bool,
    pub atomic: Duration,
    pub write_poll_interval: Duration,
    pub binary_interval: Duration,
    pub ignore_permission_errors: bool,
    pub config_snapshot: Value,
    pub exit_crash: bool,
    pub on_change_only: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub dump: bool,
    pub restart_key: Option<String>,
    pub signal: String,
    pub env: BTreeMap<String, String>,
    pub events: BTreeMap<String, String>,
}

impl Settings {
    pub fn load(cli: Cli) -> Result<Self, String> {
        let path = cli.cwd.as_deref().unwrap_or(Path::new("."));
        #[cfg(unix)]
        let cwd = path.canonicalize();
        #[cfg(windows)]
        let cwd = std::path::absolute(path);
        let cwd = cwd.map_err(|err| format!("working directory: {err}"))?;
        if !cwd.is_dir() {
            return Err(format!("{} is not a directory", cwd.display()));
        }
        let mut values = Object::new();
        let mut loaded = Vec::new();
        if let Some(home) = env::home_dir()
            && let Some((path, global)) = preferred_config(&home)?
        {
            loaded.push(path);
            values = global;
        }

        let package_path = cwd.join("package.json");
        let package_result = read_object(&package_path);
        let local = match cli.config {
            Some(path) => {
                let path = cwd.join(path);
                let config = read_object(&path)?.ok_or_else(|| {
                    format!("configuration file {} does not exist", path.display())
                })?;
                loaded.push(path);
                config
            }
            None => match preferred_config(&cwd)? {
                Some((path, local)) => {
                    if !loaded.contains(&path) {
                        loaded.push(path);
                    }
                    local
                }
                None => {
                    let package = package_result.as_ref().map_err(Clone::clone)?.as_ref();
                    package
                        .and_then(|p| {
                            p.get("rustmonConfig")
                                .or_else(|| p.get("nodemonConfig"))
                        })
                        .map(|value| {
                            loaded.push(package_path.clone());
                            value
                                .as_object()
                                .cloned()
                                .ok_or("package configuration must be an object")
                        })
                        .transpose()?
                        .unwrap_or_default()
                }
            },
        };
        merge(&mut values, local);
        merge(&mut values, cli.values);

        let package = package_result.ok().flatten().unwrap_or_default();
        let (command, extensions) = resolve_command(
            &cwd,
            &values,
            &package,
            cli.positional,
            cli.boundary,
            cli.module_settings,
        )?;
        let watch = match values.get("watch") {
            Some(Value::Bool(false)) => Vec::new(),
            Some(value) => strings(value, "watch")?,
            None => vec![".".into()],
        };
        let mut ignore = match values.get("ignoreRoot") {
            Some(value) => strings(value, "ignoreRoot")?,
            None => DEFAULT_IGNORES.iter().map(|rule| (*rule).into()).collect(),
        };
        if let Some(value) = values.get("ignore") {
            ignore.extend(strings(value, "ignore")?);
        }
        let restart_key = match values.get("restartable") {
            Some(Value::Bool(false)) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or("restartable must be a string or false")?
                    .to_lowercase(),
            ),
            None => Some("rs".into()),
        };
        let empty = Object::new();
        let watch_options = values
            .get("watchOptions")
            .map(|value| value.as_object().ok_or("watchOptions must be an object"))
            .transpose()?
            .unwrap_or(&empty);
        if let Some(ignored) = watch_options.get("ignored") {
            ignore.extend(strings(ignored, "watchOptions.ignored")?);
        }
        let watch_depth = watch_options
            .get("depth")
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or("watchOptions.depth must be a non-negative integer")
            })
            .transpose()?;
        let write_stability = match watch_options.get("awaitWriteFinish") {
            Some(Value::Bool(true)) => Duration::from_secs(2),
            Some(Value::Object(options)) => duration(options, "stabilityThreshold", 2000.0)?,
            Some(Value::Bool(false)) | None => Duration::ZERO,
            _ => return Err("watchOptions.awaitWriteFinish must be a boolean or object".into()),
        };
        let write_poll_interval = watch_options
            .get("awaitWriteFinish")
            .and_then(Value::as_object)
            .map(|options| duration(options, "pollInterval", 100.0))
            .transpose()?
            .unwrap_or(Duration::from_millis(100))
            .max(Duration::from_millis(1));
        let atomic = match watch_options.get("atomic") {
            Some(Value::Bool(true)) => Duration::from_millis(100),
            Some(Value::Bool(false)) | None => Duration::ZERO,
            Some(Value::Number(_)) => duration(watch_options, "atomic", 100.0)?,
            _ => return Err("watchOptions.atomic must be a boolean or number".into()),
        };
        let interval = if watch_options.contains_key("interval") {
            duration(watch_options, "interval", 100.0)?
        } else if values.contains_key("watchInterval") || values.contains_key("watch_interval") {
            let key = if values.contains_key("watchInterval") {
                "watchInterval"
            } else {
                "watch_interval"
            };
            duration(&values, key, 100.0)?
        } else {
            duration(&values, "pollingInterval", 100.0)?
        }
        .max(Duration::from_millis(1));
        let polling_default = boolean(&values, "legacyWatch", false)?;
        let polling = match env::var("CHOKIDAR_USEPOLLING").as_deref() {
            Ok("true" | "1") => true,
            Ok("false" | "0") => false,
            _ => boolean(watch_options, "usePolling", polling_default)?,
        };
        let binary_interval =
            duration(watch_options, "binaryInterval", 300.0)?.max(Duration::from_millis(1));
        let interval = env::var("CHOKIDAR_INTERVAL")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(|ms| Duration::from_millis(ms.max(1)))
            .filter(|interval| std::time::Instant::now().checked_add(*interval).is_some())
            .unwrap_or(interval);
        let stdin = boolean(&values, "stdin", true)?;
        let signal = string(&values, "signal")?.unwrap_or("SIGUSR2").to_owned();
        let delay = duration(&values, "delay", 0.0)?;
        let config_snapshot = json!({
            "run": false,
            "required": true,
            "system": { "cwd": cwd.to_string_lossy() },
            "dirs": watch.iter().map(|rule| cwd.join(rule).to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "loaded": loaded.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>(),
            "timeout": 1000,
            "lastStarted": 0,
            "signal": signal,
            "options": values,
            "command": command.as_ref().map(|item| json!({
                "raw": { "executable": item.program.to_string_lossy(),
                    "args": item.args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>() },
                "string": format!("{:?} {:?}", item.program, item.args),
            })),
        });
        let watch_cwd =
            string(watch_options, "cwd")?.map_or_else(|| cwd.clone(), |dir| cwd.join(dir));
        let advanced_ipc = match string(&values, "serialization")? {
            None | Some("json") => false,
            Some("advanced") => true,
            Some(_) => return Err("serialization must be json or advanced".into()),
        };
        let mut settings = Self {
            cwd,
            command,
            watch,
            ignore,
            extensions,
            delay,
            interval,
            polling,
            stdin,
            stdout: boolean(&values, "stdout", true)?,
            colours: boolean(&values, "colours", true)?,
            spawn: boolean(&values, "spawn", false)?,
            advanced_ipc,
            watch_depth,
            watch_cwd,
            disable_globbing: boolean(watch_options, "disableGlobbing", false)?,
            persistent: boolean(watch_options, "persistent", true)?,
            follow_symlinks: boolean(watch_options, "followSymlinks", true)?,
            write_stability,
            ignore_initial: boolean(watch_options, "ignoreInitial", true)?,
            atomic,
            write_poll_interval,
            binary_interval,
            ignore_permission_errors: boolean(watch_options, "ignorePermissionErrors", true)?,
            exit_crash: boolean(&values, "exitCrash", false)?
                || boolean(&values, "exitcrash", false)?,
            on_change_only: boolean(&values, "runOnChangeOnly", false)?,
            quiet: boolean(&values, "quiet", false)?,
            verbose: boolean(&values, "verbose", false)?,
            dump: cli.dump,
            restart_key: if stdin { restart_key } else { None },
            signal,
            env: dictionary(&values, "env", true)?,
            events: event_commands(&values)?,
            config_snapshot,
        };
        if values.get("watch") != Some(&Value::Bool(false)) && settings.watch.is_empty() {
            settings.watch.push(".".into());
        }
        settings.config_snapshot["options"]["watch"] = json!(settings.watch);
        settings.config_snapshot["options"]["ignore"] = json!(settings.ignore);
        settings.config_snapshot["options"]["ext"] = json!(settings.extensions.join(","));
        if let Some(command) = &settings.command {
            settings.config_snapshot["options"]["execOptions"] = command.exec_options.clone();
        }
        let monitor = settings
            .watch
            .iter()
            .cloned()
            .chain(settings.ignore.iter().map(|rule| format!("!{rule}")))
            .collect::<Vec<_>>();
        settings.config_snapshot["options"]["monitor"] = json!(monitor);
        settings.config_snapshot["options"]["stdin"] = json!(settings.stdin);
        settings.config_snapshot["options"]["stdout"] = json!(settings.stdout);
        settings.config_snapshot["options"]["restartable"] = json!(
            settings
                .restart_key
                .as_deref()
                .map_or(Value::Bool(false), |key| json!(key))
        );
        Ok(settings)
    }

    pub fn summary(&self) -> String {
        let mut config = self.config_snapshot.clone();
        config["required"] = json!(false);
        config["version"] = json!(env!("CARGO_PKG_VERSION"));
        config["platform"] = json!(format!("{} {}", env::consts::OS, env::consts::ARCH));
        config["options"]["delay"] = json!(self.delay.as_millis() as u64);
        config["options"]["legacyWatch"] = json!(self.polling);
        config["options"]["pollingInterval"] = json!(self.interval.as_millis() as u64);
        format!("{config:#}\n")
    }
}

fn preferred_config(dir: &Path) -> Result<Option<(PathBuf, Object)>, String> {
    for name in ["rustmon.json", "nodemon.json"] {
        let path = dir.join(name);
        if let Some(config) = read_object(&path)? {
            return Ok(Some((path, config)));
        }
    }
    Ok(None)
}

fn read_object(path: &Path) -> Result<Option<Object>, String> {
    let input = match fs::read_to_string(path) {
        Ok(input) => input,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    serde_json::from_str(input.trim_start_matches('\u{feff}'))
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn merge(base: &mut Object, overrides: Object) {
    for (key, value) in overrides {
        match (base.get_mut(&key), value) {
            (Some(Value::Object(base)), Value::Object(new)) => merge(base, new),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

fn string<'a>(values: &'a Object, key: &str) -> Result<Option<&'a str>, String> {
    values
        .get(key)
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| format!("{key} must be a string"))
        })
        .transpose()
}

fn boolean(values: &Object, key: &str, default: bool) -> Result<bool, String> {
    match values.get(key) {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| format!("{key} must be a boolean")),
        None => Ok(default),
    }
}

fn duration(values: &Object, key: &str, default: f64) -> Result<Duration, String> {
    let milliseconds = match values.get(key) {
        Some(value) => value
            .as_f64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            .ok_or_else(|| format!("{key} must be a number of milliseconds"))?,
        None => default,
    };
    let duration =
        Duration::try_from_secs_f64(milliseconds / 1000.0).map_err(|_| format!("invalid {key}"))?;
    if std::time::Instant::now().checked_add(duration).is_none() {
        return Err(format!("{key} is too large"));
    }
    Ok(duration)
}

fn strings(value: &Value, key: &str) -> Result<Vec<String>, String> {
    match value {
        Value::String(value) => Ok(vec![value.clone()]),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{key} must contain strings"))
            })
            .collect(),
        _ => Err(format!("{key} must be a string or an array of strings")),
    }
}

fn args_from(values: &Object, key: &str) -> Result<Vec<OsString>, String> {
    values
        .get(key)
        .map(|value| strings(value, key))
        .transpose()
        .map(|args| {
            args.unwrap_or_default()
                .into_iter()
                .map(OsString::from)
                .collect()
        })
}

fn dictionary(
    values: &Object,
    key: &str,
    scalar: bool,
) -> Result<BTreeMap<String, String>, String> {
    let Some(value) = values.get(key) else {
        return Ok(BTreeMap::new());
    };
    let object = value
        .as_object()
        .ok_or_else(|| format!("{key} must be an object"))?;
    object
        .iter()
        .map(|(name, value)| {
            let text = match value {
                Value::String(text) => text.clone(),
                Value::Bool(_) | Value::Number(_) if scalar => value.to_string(),
                _ => return Err(format!("invalid {key} entry {name:?}")),
            };
            Ok((name.clone(), text))
        })
        .collect()
}

fn event_commands(values: &Object) -> Result<BTreeMap<String, String>, String> {
    let Some(events) = values.get("events") else {
        return Ok(BTreeMap::new());
    };
    let events = events.as_object().ok_or("events must be an object")?;
    events
        .iter()
        .map(|(name, command)| {
            strings(command, "events").map(|parts| (name.clone(), parts.join(" ")))
        })
        .collect()
}

fn extensions(value: &str) -> Vec<String> {
    value
        .split(|character: char| character == ',' || character.is_whitespace())
        .map(|ext| ext.trim_start_matches(['*', '.']))
        .filter(|ext| !ext.is_empty())
        .map(str::to_owned)
        .collect()
}

fn expand_script(cwd: &Path, name: &OsStr, ext: &str) -> OsString {
    if !cwd.join(name).exists() && !ext.is_empty() {
        let mut expanded = name.to_owned();
        expanded.push(".");
        expanded.push(ext);
        if cwd.join(&expanded).exists() {
            return expanded;
        }
    }
    name.to_owned()
}

fn resolve_command(
    cwd: &Path,
    values: &Object,
    package: &Object,
    mut positional: Vec<OsString>,
    boundary: Option<usize>,
    module_settings: bool,
) -> Result<(Option<Launch>, Vec<String>), String> {
    let extension_setting = string(values, "ext")?.map(extensions);
    let first_ext = extension_setting
        .as_ref()
        .and_then(|ext| ext.first())
        .map_or("js", String::as_str);
    let mut script = string(values, "script")?.map(OsString::from);
    let mut executable = values.get("exec").cloned();
    let eligible = boundary.unwrap_or(positional.len());
    let candidate = positional
        .iter()
        .position(|arg| {
            !arg.as_encoded_bytes().starts_with(b"-")
                && cwd.join(expand_script(cwd, arg, first_ext)).exists()
        })
        .or_else(|| {
            if script.is_none() {
                positional[..eligible].iter().position(|arg| {
                    !arg.as_encoded_bytes().starts_with(b"-")
                        && Path::new(arg).extension().is_some()
                })
            } else {
                None
            }
        });
    let mut position = eligible;
    if let Some(index) = candidate
        && !module_settings
    {
        script = Some(positional.remove(index));
        position = index;
    }
    if script.is_none() && executable.is_none() {
        if let Some(main) = package.get("main").and_then(Value::as_str) {
            script = Some(main.into());
        } else if cwd.join("index.js").is_file() {
            script = Some("index.js".into());
        } else if let Some(start) = package
            .get("scripts")
            .and_then(|scripts| scripts.get("start"))
            .and_then(Value::as_str)
        {
            if start.split_whitespace().any(|word| {
                let name = Path::new(word.trim_matches(['\'', '"'])).file_name();
                name.is_some_and(|name| name == "rustmon" || name == "nodemon")
            }) {
                return Err("package.json scripts.start invokes a watcher. Supply the app script explicitly.".into());
            }
            executable = Some(Value::String(start.into()));
        }
    }
    if let Some(path) = script.as_mut() {
        *path = expand_script(cwd, path, first_ext);
    }
    let ext = script
        .as_deref()
        .and_then(|script| Path::new(script).extension())
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let mut watched = extension_setting.unwrap_or_else(|| {
        if matches!(ext, "" | "js" | "mjs" | "cjs") {
            extensions("js,mjs,cjs,json")
        } else {
            vec![ext.into(), "json".into()]
        }
    });

    let exec_map = dictionary(values, "execMap", false)?;
    let implicit_coffee = executable.is_none()
        && !exec_map.contains_key(ext)
        && matches!(ext, "coffee" | "litcoffee");
    if executable.is_none() {
        let node_options = env::var("NODE_OPTIONS").unwrap_or_default();
        let fallback = match ext {
            "py" => Some("python"),
            "rb" => Some("ruby"),
            "ts" if !node_options.split_whitespace().any(|part| {
                matches!(
                    part.split('=').next(),
                    Some("--loader" | "--import" | "--experimental-loader")
                )
            }) =>
            {
                Some("ts-node")
            }
            "coffee" | "litcoffee" => {
                if values.get("ext").is_none() {
                    watched = extensions("coffee,litcoffee,json");
                }
                Some("coffee")
            }
            _ => None,
        };
        executable = exec_map
            .get(ext)
            .map(String::as_str)
            .or(fallback)
            .map(|command| Value::String(command.into()));
    }
    if executable.is_none() && script.is_none() {
        return Ok((None, watched));
    }

    let mut args = args_from(values, "execArgs")?;
    if executable.as_ref().is_none_or(|exec| exec == "node") {
        args.extend(args_from(values, "nodeArgs")?);
    }
    if implicit_coffee {
        args.extend(positional.drain(..position));
        position = 0;
        if !args.is_empty() {
            args = vec!["--nodejs".into(), args.join(OsStr::new(" "))];
        }
    }
    let script_name = script.as_deref().map(OsStr::to_string_lossy);
    let mut executable_name = executable
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or("node")
        .to_owned();
    let substitutions = [
        (b"{{pwd}}".as_slice(), Some(cwd.as_os_str())),
        (b"{{filename}}".as_slice(), script.as_deref()),
    ];
    let mut shell = None;
    #[cfg(windows)]
    let mut shell_env = Vec::new();
    let program = match executable {
        None => OsString::from("node"),
        Some(Value::Array(parts)) => {
            let mut parts = strings(&Value::Array(parts), "exec")?.into_iter();
            let program = parts
                .next()
                .filter(|name| !name.is_empty())
                .ok_or("exec cannot be empty")?;
            args.splice(0..0, parts.map(OsString::from));
            executable_name = program.clone();
            program.into()
        }
        Some(Value::String(command)) if !command.trim().is_empty() => {
            if command
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/_.-+".contains(&byte))
            {
                command.into()
            } else {
                shell = Some(OsString::from(command));
                if cfg!(windows) {
                    env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into())
                } else {
                    OsString::from("sh")
                }
            }
        }
        _ => return Err("exec must be a non-empty string or array of strings".into()),
    };
    let mut uses_filename = false;
    for arg in &mut args {
        let (expanded, used) = interpolate(arg, &substitutions, false);
        *arg = expanded;
        uses_filename |= used;
    }
    let exec_args = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let uses_shell = shell.is_some();
    if let Some(command) = shell {
        #[allow(unused_mut)]
        let (mut expanded, used) = interpolate(&command, &substitutions, true);
        uses_filename |= used;
        #[cfg(unix)]
        {
            expanded.push(" \"$@\"");
            args.splice(0..0, ["-c".into(), expanded, "rustmon".into()]);
        }
        #[cfg(windows)]
        {
            args.insert(0, expanded);
            shell_env = substitutions
                .iter()
                .enumerate()
                .filter_map(|(index, (_, value))| {
                    value
                        .map(|value| (format!("RUSTMON_TEMPLATE_{index}").into(), value.to_owned()))
                })
                .collect();
        }
    }
    let exec_options = json!({
        "script": if uses_filename { None } else { script_name },
        "exec": executable_name,
        "ext": watched.join(","),
        "args": positional.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>(),
        "execArgs": exec_args,
        "scriptPosition": position,
        "env": values.get("env").cloned().unwrap_or_else(|| json!({})),
    });
    if !uses_filename && let Some(script) = script {
        positional.insert(position, script);
    }
    args.extend(args_from(values, "args")?);
    args.extend(positional);
    Ok((
        Some(Launch {
            program,
            args,
            shell: uses_shell,
            exec_options,
            #[cfg(windows)]
            shell_env,
        }),
        watched,
    ))
}

type Substitution<'a> = (&'a [u8], Option<&'a OsStr>);

#[cfg(unix)]
fn interpolate(
    value: &OsStr,
    substitutions: &[Substitution<'_>; 2],
    shell: bool,
) -> (OsString, bool) {
    let mut remaining = value.as_bytes();
    let mut result = Vec::new();
    let mut quote = None;
    let mut uses_filename = false;
    while let Some((&byte, rest)) = remaining.split_first() {
        if let Some((index, (key, replacement))) = substitutions
            .iter()
            .enumerate()
            .find(|(_, (key, replacement))| replacement.is_some() && remaining.starts_with(key))
        {
            let replacement = replacement.expect("a replacement was selected").as_bytes();
            uses_filename |= index == 1;
            if shell {
                append_shell_word(&mut result, replacement, quote);
            } else {
                result.extend_from_slice(replacement);
            }
            remaining = &remaining[key.len()..];
            continue;
        }
        result.push(byte);
        remaining = rest;
        if shell {
            match (byte, quote) {
                (b'\\', None | Some(b'"')) if !rest.is_empty() => {
                    result.push(rest[0]);
                    remaining = &rest[1..];
                }
                (b'\'' | b'"', None) => quote = Some(byte),
                (_, Some(open)) if byte == open => quote = None,
                _ => {}
            }
        }
    }
    (OsString::from_vec(result), uses_filename)
}

#[cfg(unix)]
fn append_shell_word(output: &mut Vec<u8>, word: &[u8], quote: Option<u8>) {
    if quote.is_none() {
        output.push(b'\'');
    }
    for &byte in word {
        match (byte, quote) {
            (b'\'', None | Some(b'\'')) => output.extend_from_slice(b"'\\''"),
            (b'$' | b'`' | b'"' | b'\\', Some(b'"')) => output.extend_from_slice(&[b'\\', byte]),
            _ => output.push(byte),
        }
    }
    if quote.is_none() {
        output.push(b'\'');
    }
}

#[cfg(windows)]
fn interpolate(
    value: &OsStr,
    substitutions: &[Substitution<'_>; 2],
    shell: bool,
) -> (OsString, bool) {
    let value = value.to_string_lossy();
    let uses_filename = substitutions[1].1.is_some() && value.contains("{{filename}}");
    let mut result = value.into_owned();
    for (index, (key, replacement)) in substitutions.iter().enumerate() {
        if let Some(replacement) = replacement {
            let key = std::str::from_utf8(key).expect("ASCII placeholder");
            let replacement = replacement.to_string_lossy();
            if shell {
                result = result.replace(&format!("\"{key}\""), key);
                result = result.replace(key, &format!("\"%RUSTMON_TEMPLATE_{index}%\""));
            } else {
                result = result.replace(key, &replacement);
            }
        }
    }
    (result.into(), uses_filename)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn shell_placeholders_preserve_path_bytes_and_quotes() {
        let filename = OsString::from_vec(b"a' \"$HOME\" \\ \xff.js".to_vec());
        let substitutions = [
            (b"{{pwd}}".as_slice(), None),
            (b"{{filename}}".as_slice(), Some(filename.as_os_str())),
        ];
        for template in [
            "printf '%s' {{filename}}",
            "printf '%s' '{{filename}}'",
            "printf '%s' \"{{filename}}\"",
        ] {
            let (command, used) = interpolate(OsStr::new(template), &substitutions, true);
            assert!(used);
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, filename.as_bytes());
        }
    }
}
