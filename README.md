# Rustmon

[![crates.io](https://img.shields.io/crates/v/rustmon.svg)](https://crates.io/crates/rustmon)
[![npm](https://img.shields.io/npm/v/rustmon.svg)](https://www.npmjs.com/package/rustmon)
[![CI](https://github.com/rudythe-dev/rustmon/actions/workflows/verify.yml/badge.svg)](https://github.com/rudythe-dev/rustmon/actions/workflows/verify.yml)

Rustmon is a Rust rewrite of the [nodemon](https://github.com/remy/nodemon)
development watcher, compatible with its CLI and Node module API. The Rust
executable handles file watching, application processes, signals,
configuration and restart decisions. A small Node adapter exposes the module
API and npm command. Existing `nodemon.json` / `nodemonConfig` configuration
keeps working unchanged.

## Install

Standalone executable (Rust 1.88 or newer to build):

```sh
cargo install rustmon
```

Node module and npm command:

```sh
npm install --save-dev rustmon
npx rustmon server.js
```

The npm install script builds the executable with Cargo. Set `RUSTMON_BIN` to
the full path of an existing Rustmon executable to use that build instead.
JavaScript applications and
the npm adapter need Node.js; the standalone executable does not.

## Run

```sh
rustmon server.js
rustmon --watch src --ext js,json --delay 250ms server.js
rustmon --inspect server.js -- --port 3000
rustmon --exec 'python3 -u' app.py
rustmon --help config
```

With no script argument, Rustmon checks `package.json`'s `main`, `index.js`
and `scripts.start` in that order. Type `rs` and press Enter to restart.
`--no-stdin` gives the app control of standard input. Rustmon keeps watching
after a child exits. Use `--exitcrash` to propagate a failure status.

Rustmon uses inotify on Linux, kqueue on macOS, and native directory notifications
on Windows. If the native backend cannot register the requested paths, Rustmon
falls back to polling. Other Unix platforms use polling. `--legacy-watch` forces
polling and `--polling-interval` sets its interval. Unix uses process groups and
Windows uses Job Objects for cleanup. The Linux backend is exercised by the
test suite; the macOS and Windows backends compile in CI but have had less
real-world testing so far.

## Configuration

The project configuration comes from the first available source in this order.

1. `rustmon.json`
2. `nodemon.json`
3. `rustmonConfig` in `package.json`
4. `nodemonConfig` in `package.json`

`--config` selects a specific project file. Project values override the home
configuration. Programmatic options and CLI arguments take precedence over both.

```json
{
  "watch": ["src", "server.js"],
  "ignore": ["**/*.test.js"],
  "ext": "js,mjs,cjs,json",
  "delay": 250,
  "env": { "NODE_ENV": "development" },
  "watchOptions": {
    "awaitWriteFinish": { "stabilityThreshold": 150 }
  }
}
```

JSON delays are in milliseconds. On the CLI, `--delay 0.25` and
`--delay 250ms` are equivalent. Quote glob arguments to keep shell expansion
from changing them. You can configure shell commands for `start`, `restart`,
`exit`, `crash`, `config:update` and `quit` under `events`. Restart hooks receive
the file list through `FILENAME`.

## Node module and child-process IPC

```js
const rustmon = require('rustmon');

rustmon({ script: 'server.js', stdout: false })
  .on('start', () => console.log('Server started'))
  .on('restart', (files) => console.log('Changed files', files))
  .on('readable', () => {
    rustmon.stdout.pipe(process.stdout);
    rustmon.stderr.pipe(process.stderr);
  });
```

The module accepts settings, an argument array or a CLI string. It exposes
`restart()`, `reset()`, `config`, the event listener methods and
`emit('quit')`. Emit `config:update` with a settings patch to reload an active
instance. Node applications launched with the default IPC mode can exchange
JSON messages using `process.send()` in the app and `rustmon.send()` in its
parent. Use `--spawn` to launch without the app IPC channel.

Use the npm command with an `ipc` stdio channel to subscribe to child messages
with `{ type, data }` or send commands such as `restart`, `quit` and
`config:update`. On Unix, the standalone executable also accepts a parent
Node IPC channel in JSON mode.

`watchOptions.ignored` accepts glob strings and, when using the module API,
JavaScript regular expressions and predicates. The Rust watcher implements
its own matching, notification backends and polling. The glob grammar covers
globstars, braces and ranges, extglobs, bracket ranges, and POSIX character
classes. Matching is verified against minimatch (with `dot: true`, the
options nodemon uses for its rules) by a corpus of 182 pattern/path cases in
`test/glob-corpus.json`, run as part of `cargo test`. One intentional
difference: a leading `!` is read as extglob negation (`!(*.spec).js`), where
minimatch reads it as whole-pattern negation.

JSON is the default app IPC serialization. Set `serialization: 'advanced'` to
exchange V8 values such as `Map`, `BigInt` and `Buffer`. A standalone Unix
process can also receive commands from a Node parent using advanced
serialization. JSON IPC on Unix supports forwarding Node socket and server
handles. Handle transfer is not available on Windows or in advanced mode.

## Update notices

The npm command checks GitHub for a newer rustmon release at most once a
day and prints a one-line notice when one exists. By default it reads
`https://raw.githubusercontent.com/rudythe-dev/rustmon/main/update.json`.
Point `RUSTMON_UPDATE_URL`
at another HTTPS endpoint to override where it looks; the endpoint must
return JSON with a `version` field (an npm-style `dist-tags.latest` or a
GitHub release `tag_name` also work):

```sh
RUSTMON_UPDATE_URL=https://example.com/rustmon/latest.json npx rustmon server.js
```

The check runs at most once a day, is cached under `~/.cache/rustmon`, and
only prints when stderr is a terminal. `--no-update-notifier` (or the
`noUpdateNotifier` setting) suppresses it.

## Tests

```sh
cargo test --locked
npm test
```

The Node tests exercise the module API, the npm command, child-process IPC and
watcher configuration with real processes. The Rust tests include the glob
corpus described above. The GitHub Actions workflow runs the Rust and Node
suites across Linux, macOS and Windows. The Node handle integration test
needs permission to open a loopback socket.
