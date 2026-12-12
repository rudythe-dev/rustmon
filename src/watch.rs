#[cfg(target_os = "linux")]
mod inotify;
#[cfg(target_os = "macos")]
mod kqueue;
mod pattern;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
use inotify::Native;
#[cfg(target_os = "macos")]
use kqueue::Native;
#[cfg(windows)]
use windows::Native;

use crate::config::Settings;
use pattern::Pattern;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, Metadata},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

pub struct Watcher {
    roots: Vec<Root>,
    ignore: Vec<Pattern>,
    extensions: Vec<String>,
    snapshot: BTreeMap<PathBuf, Stamp>,
    initial: Option<BTreeMap<PathBuf, Stamp>>,
    pub initial_files: Vec<PathBuf>,
    next_scan: Instant,
    next_binary: Instant,
    next_text: Instant,
    next_stability_check: Instant,
    interval: Duration,
    binary_interval: Duration,
    write_poll_interval: Duration,
    write_stability: Duration,
    atomic: Duration,
    pending: BTreeMap<PathBuf, Pending>,
    ignore_permission_errors: bool,
    depth: Option<usize>,
    follow_symlinks: bool,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    native: Option<Native>,
}

struct Root {
    path: PathBuf,
    patterns: Vec<Pattern>,
    explicit_names: bool,
}

struct Pending {
    when: Instant,
    removed: bool,
}

#[derive(Clone)]
struct Stamp {
    visible: bool,
    #[cfg(unix)]
    identity: (u64, u64),
    bytes: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    created: Option<std::time::SystemTime>,
}

impl PartialEq for Stamp {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(unix)]
        if self.identity != other.identity || self.changed != other.changed {
            return false;
        }
        #[cfg(windows)]
        if self.created != other.created {
            return false;
        }
        self.bytes == other.bytes && self.modified == other.modified
    }
}

impl From<Metadata> for Stamp {
    fn from(value: Metadata) -> Self {
        Self {
            visible: true,
            #[cfg(unix)]
            identity: (value.dev(), value.ino()),
            bytes: value.len(),
            modified: value.modified().ok(),
            #[cfg(unix)]
            changed: (value.ctime(), value.ctime_nsec()),
            #[cfg(windows)]
            created: value.created().ok(),
        }
    }
}

impl Watcher {
    pub fn new(settings: &Settings) -> Result<Self, String> {
        let mut roots = Vec::new();
        let mut negative_watch = Vec::new();
        for rule in &settings.watch {
            if let Some(negative) = rule.strip_prefix('!').filter(|rule| !rule.starts_with('(')) {
                negative_watch.push(negative);
                continue;
            }
            let rule = if rule == ".*" && !settings.disable_globbing {
                "*.*"
            } else {
                rule
            };
            let path = settings.watch_cwd.join(rule);
            if !settings.disable_globbing && pattern::contains_glob(rule) {
                let base: PathBuf = path
                    .components()
                    .take_while(|part| !pattern::contains_glob(&part.as_os_str().to_string_lossy()))
                    .collect();
                let mut full = normalize(&path).to_string_lossy().into_owned();
                if !rule.starts_with('.') && Path::new(rule).components().count() == 1 {
                    full = normalize(&base)
                        .join("**")
                        .join(rule)
                        .to_string_lossy()
                        .into_owned();
                }
                full = recursive_suffix(&full);
                let explicit_names = rule != "*.*" && full.ends_with("*.*");
                roots.push(Root {
                    path: normalize(&base),
                    patterns: Pattern::expand(&full)?,
                    explicit_names,
                });
            } else {
                roots.push(Root {
                    path: normalize(&path),
                    patterns: Vec::new(),
                    explicit_names: false,
                });
            }
        }
        let mut ignore = Vec::new();
        for rule in settings
            .ignore
            .iter()
            .map(String::as_str)
            .chain(negative_watch)
        {
            let relative = rule.starts_with("./")
                || rule.starts_with("../")
                || cfg!(windows) && (rule.starts_with(".\\") || rule.starts_with("..\\"));
            let full = if relative {
                normalize(&settings.watch_cwd.join(rule))
                    .to_string_lossy()
                    .into_owned()
            } else {
                rule.to_owned()
            };
            ignore.extend(Pattern::expand(&recursive_suffix(&full))?);
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let native = if settings.polling {
            None
        } else {
            Native::new().ok()
        };
        let mut watcher = Self {
            roots,
            ignore,
            extensions: settings.extensions.clone(),
            snapshot: BTreeMap::new(),
            initial: None,
            initial_files: Vec::new(),
            next_scan: Instant::now(),
            next_binary: Instant::now(),
            next_text: Instant::now(),
            next_stability_check: Instant::now(),
            interval: settings.interval,
            binary_interval: settings.binary_interval,
            write_poll_interval: settings.write_poll_interval,
            write_stability: settings.write_stability,
            atomic: settings.atomic,
            pending: BTreeMap::new(),
            ignore_permission_errors: settings.ignore_permission_errors,
            depth: settings.watch_depth,
            follow_symlinks: settings.follow_symlinks,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            native,
        };
        let (snapshot, initial_files) = watcher.scan(true)?;
        watcher.initial_files = initial_files;
        if settings.ignore_initial {
            watcher.snapshot = snapshot;
        } else {
            watcher.next_scan = Instant::now();
            watcher.initial = Some(snapshot);
        }
        Ok(watcher)
    }

    pub fn backend(&self) -> &'static str {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if self.native.is_some() {
            return Native::NAME;
        }
        "polling"
    }

    pub fn changes(&mut self) -> Result<Vec<PathBuf>, String> {
        if self.roots.is_empty() {
            return Ok(Vec::new());
        }
        let now = Instant::now();
        let current = if let Some(initial) = self.initial.take() {
            Some(initial)
        } else if self.scan_due() {
            let (mut current, _) = self.scan(false)?;
            if self.backend() == "polling" {
                let check_binary = now >= self.next_binary;
                let check_text = now >= self.next_text;
                if check_binary {
                    self.next_binary = now + self.binary_interval;
                }
                if check_text {
                    self.next_text = now + self.interval;
                }
                if !check_binary || !check_text {
                    let deferred = |path: &Path| {
                        if binary(path) {
                            !check_binary
                        } else {
                            !check_text
                        }
                    };
                    current.retain(|path, _| !deferred(path));
                    current.extend(
                        self.snapshot
                            .iter()
                            .filter(|(path, _)| deferred(path))
                            .map(|(path, stamp)| (path.clone(), stamp.clone())),
                    );
                }
                self.next_scan = self.next_binary.min(self.next_text);
            }
            Some(current)
        } else {
            None
        };
        if let Some(mut current) = current {
            for (path, stamp) in &mut current {
                stamp.visible = self
                    .snapshot
                    .get(path)
                    .is_some_and(|previous| previous.visible)
                    || self
                        .pending
                        .get(path)
                        .is_some_and(|pending| pending.removed);
                if self.snapshot.get(path) != Some(stamp) {
                    self.pending.insert(
                        path.clone(),
                        Pending {
                            when: now + self.write_stability,
                            removed: false,
                        },
                    );
                }
            }
            for (path, previous) in &self.snapshot {
                if !current.contains_key(path) {
                    let recently_added = self
                        .pending
                        .get(path)
                        .is_some_and(|pending| !pending.removed)
                        && !previous.visible;
                    if recently_added {
                        self.pending.remove(path);
                    } else {
                        self.pending.insert(
                            path.clone(),
                            Pending {
                                when: now + self.atomic,
                                removed: true,
                            },
                        );
                    }
                }
            }
            self.snapshot = current;
        }
        let mut ready = Vec::new();
        self.pending.retain(|path, change| {
            if now < change.when {
                return true;
            }
            if let Some(stamp) = self.snapshot.get_mut(path) {
                stamp.visible = true;
            }
            ready.push(path.clone());
            false
        });
        Ok(ready)
    }

    fn scan_due(&mut self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(native) = &mut self.native {
            match native.has_events() {
                Ok(ready) => {
                    let now = Instant::now();
                    return ready
                        || (!self.write_stability.is_zero()
                            && !self.pending.is_empty()
                            && now >= self.next_stability_check);
                }
                Err(_) => self.native = None,
            }
        }
        Instant::now() >= self.next_scan
    }

    fn scan(&mut self, initial: bool) -> Result<(BTreeMap<PathBuf, Stamp>, Vec<PathBuf>), String> {
        let mut scan = Scan {
            observed: initial.then(BTreeSet::new),
            ignore_permission_errors: self.ignore_permission_errors,
            errors: Vec::new(),
            depth: self.depth,
            follow_symlinks: self.follow_symlinks,
            include_hidden: self
                .roots
                .iter()
                .any(|root| root.path.components().any(is_hidden)),
            files: BTreeMap::new(),
            directories: BTreeSet::new(),
            ignore: &self.ignore,
            extensions: &self.extensions,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            native: self.native.as_mut(),
        };
        for root in &self.roots {
            // The parent reports removal, recreation and atomic replacement of the root.
            if let Some(parent) = root.path.ancestors().skip(1).find(|parent| parent.is_dir()) {
                scan.register(parent);
            }
            scan.visit(root, &root.path, 0, &mut BTreeSet::new());
        }
        if let Some(error) = scan.errors.pop() {
            return Err(error);
        }
        let observed = scan
            .observed
            .map_or_else(Vec::new, |paths| paths.into_iter().collect());
        let files = scan.files;
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(native) = &mut self.native
            && native.finish_scan().is_err()
        {
            self.native = None;
        }
        let now = Instant::now();
        self.next_scan = now + self.interval.min(self.binary_interval);
        self.next_stability_check = now + self.write_poll_interval;
        Ok((files, observed))
    }
}

struct Scan<'a> {
    observed: Option<BTreeSet<PathBuf>>,
    ignore_permission_errors: bool,
    errors: Vec<String>,
    depth: Option<usize>,
    follow_symlinks: bool,
    include_hidden: bool,
    files: BTreeMap<PathBuf, Stamp>,
    directories: BTreeSet<PathBuf>,
    ignore: &'a [Pattern],
    extensions: &'a [String],
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    native: Option<&'a mut Native>,
}

impl Scan<'_> {
    fn register(&mut self, path: &Path) {
        if self.directories.insert(path.to_owned()) {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if let Some(native) = &mut self.native {
                native.watch(path, true);
            }
        }
    }

    fn visit(&mut self, root: &Root, path: &Path, depth: usize, parents: &mut BTreeSet<PathBuf>) {
        if depth != 0
            && !self.include_hidden
            && path.components().next_back().is_some_and(is_hidden)
        {
            return;
        }
        let mut metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.record_error(path, error);
                return;
            }
        };
        if metadata.is_symlink() && self.follow_symlinks {
            match fs::metadata(path) {
                Ok(target) => {
                    if let Ok(target_path) = path.canonicalize()
                        && let Some(parent) = target_path.parent()
                    {
                        self.register(parent);
                    }
                    metadata = target;
                }
                _ => return,
            }
        }
        if self
            .ignore
            .iter()
            .any(|pattern| pattern.matches(path, true, metadata.is_dir()))
        {
            return;
        }
        if metadata.is_dir() {
            if self.depth.is_some_and(|max| depth > max) {
                return;
            }
            let identity = if self.follow_symlinks {
                let Ok(identity) = path.canonicalize() else {
                    return;
                };
                if !parents.insert(identity.clone()) {
                    return;
                }
                Some(identity)
            } else {
                None
            };
            self.register(path);
            match fs::read_dir(path) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(entry) => self.visit(root, &entry.path(), depth + 1, parents),
                            Err(error) => self.record_error(path, error),
                        }
                    }
                }
                Err(error) => self.record_error(path, error),
            }
            if let Some(identity) = identity {
                parents.remove(&identity);
            }
        } else if metadata.is_file() || metadata.is_symlink() {
            if let Some(observed) = &mut self.observed {
                observed.insert(path.to_owned());
            }
            if self.accepts(root, path) {
                #[cfg(target_os = "macos")]
                if let Some(native) = &mut self.native {
                    native.watch(path, false);
                }
                self.files.insert(path.to_owned(), metadata.into());
            }
        }
    }

    fn record_error(&mut self, path: &Path, error: std::io::Error) {
        if error.kind() == std::io::ErrorKind::PermissionDenied && !self.ignore_permission_errors {
            self.errors
                .push(format!("watching {}: {error}", path.display()));
        }
    }

    fn accepts(&self, root: &Root, path: &Path) -> bool {
        let matched_name = root
            .patterns
            .iter()
            .any(|pattern| pattern.names_file(path) && pattern.matches(path, false, false));
        (root.patterns.is_empty()
            || matched_name
            || root.patterns.iter().any(|p| p.matches(path, false, false)))
            && (root.explicit_names
                || matched_name
                || (path == root.path && root.patterns.is_empty())
                || self.extensions.is_empty()
                || path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    let normalized;
                    let name = if cfg!(windows) {
                        normalized = name.to_lowercase();
                        normalized.as_str()
                    } else {
                        &name
                    };
                    self.extensions.iter().any(|ext| {
                        let normalized;
                        let ext = if cfg!(windows) {
                            normalized = ext.to_lowercase();
                            normalized.as_str()
                        } else {
                            ext.as_str()
                        };
                        name.strip_suffix(ext)
                            .is_some_and(|prefix| prefix.ends_with('.'))
                    })
                }))
    }
}

fn recursive_suffix(rule: &str) -> String {
    let windows_rule;
    let rule = if cfg!(windows) {
        windows_rule = rule.replace('\\', "/");
        windows_rule.as_str()
    } else {
        rule
    };
    if rule.ends_with("/*") && !rule.ends_with("/**/*") && !rule.contains("*.") {
        format!("{rule}*/*")
    } else if rule.ends_with('/') {
        format!("{rule}**/*")
    } else {
        rule.into()
    }
}

fn binary(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "7z" | "a"
                    | "aac"
                    | "avi"
                    | "bin"
                    | "bmp"
                    | "bz2"
                    | "class"
                    | "dat"
                    | "db"
                    | "dll"
                    | "doc"
                    | "docx"
                    | "exe"
                    | "flac"
                    | "gif"
                    | "gz"
                    | "ico"
                    | "iso"
                    | "jar"
                    | "jpeg"
                    | "jpg"
                    | "m4a"
                    | "mkv"
                    | "mov"
                    | "mp3"
                    | "mp4"
                    | "o"
                    | "ogg"
                    | "otf"
                    | "pdf"
                    | "png"
                    | "ppt"
                    | "pptx"
                    | "rar"
                    | "so"
                    | "sqlite"
                    | "tar"
                    | "tiff"
                    | "ttf"
                    | "wasm"
                    | "wav"
                    | "webm"
                    | "webp"
                    | "woff"
                    | "woff2"
                    | "xls"
                    | "xlsx"
                    | "xz"
                    | "zip"
            )
        })
}

fn is_hidden(part: Component<'_>) -> bool {
    matches!(part, Component::Normal(name) if name.as_encoded_bytes().starts_with(b"."))
}

fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            _ => result.push(part),
        }
    }
    result
}

pub fn display_files(cwd: &Path, paths: &BTreeSet<PathBuf>) -> String {
    paths
        .iter()
        .map(|path| path.strip_prefix(cwd).unwrap_or(path).display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}
