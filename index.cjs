'use strict';

const { spawn } = require('node:child_process');
const { EventEmitter } = require('node:events');
const { createInterface } = require('node:readline');
const { statSync } = require('node:fs');
const { PassThrough } = require('node:stream');
const { serialize, deserialize } = require('node:v8');
const { findBinary } = require('./bin/native.cjs');

const events = new EventEmitter();
const initialConfig = () => ({
  run: false,
  required: true,
  system: { cwd: process.cwd() },
  dirs: [],
  options: {},
  timeout: 1000,
  loaded: [],
  lastStarted: 0,
});
const config = initialConfig();
let current;
let pending;
let lastRequest;
let pendingCommands = [];
let cliClose;

function tokenize(text) {
  const args = [];
  let word = '';
  let started = false;
  let quote;
  for (let offset = 0; offset < text.length; offset += 1) {
    const ch = text[offset];
    if (ch === '\\' && quote !== "'" && offset + 1 < text.length &&
        /[\s"'\\]/.test(text[offset + 1])) {
      word += text[++offset];
      started = true;
    } else if (quote) {
      if (ch === quote) quote = undefined;
      else word += ch;
    } else if (ch === "'" || ch === '"') {
      quote = ch;
      started = true;
    } else if (/\s/.test(ch)) {
      if (started) args.push(word);
      word = '';
      started = false;
    } else {
      word += ch;
      started = true;
    }
  }
  if (quote) throw new Error('Unterminated quote in Rustmon arguments');
  if (started) args.push(word);
  if (args[0] === 'node' || args[0] === 'node.exe') args.shift();
  if (args[0] === 'rustmon' || args[0] === 'nodemon') args.shift();
  return args;
}

function request(settings) {
  if (typeof settings === 'string') return { argv: tokenize(settings) };
  if (Array.isArray(settings)) return { argv: [...settings] };
  if (settings === undefined) return { settings: {} };
  if (settings && typeof settings === 'object') return { settings: { ...settings } };
  throw new TypeError('Rustmon expects settings or CLI arguments');
}

function bridge(options, receive, done) {
  const child = spawn(findBinary(), ['--rustmon-ipc'], {
    cwd: process.cwd(),
    stdio: process.platform === 'win32' ? ['pipe', 'pipe', 'pipe'] : ['pipe', 'pipe', 'pipe', 'ipc'],
    windowsHide: true,
  });
  const lines = createInterface({ input: child.stdout });
  child.on('message', (data, handle) => receive({ type: 'message:handle', data, handle }));
  lines.on('line', (line) => {
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      receive({ type: 'error', data: 'Rustmon produced an invalid IPC frame' });
      return;
    }
    receive(message);
  });
  child.stdin.on('error', (error) => {
    if (error.code !== 'EPIPE' && error.code !== 'ERR_STREAM_DESTROYED') {
      receive({ type: 'error', data: error.message });
    }
  });
  child.stderr.resume();
  child.once('error', (error) => receive({ type: 'error', data: error.message }));
  child.once('close', (code, signal) => {
    lines.close();
    done(code, signal);
  });
  child.stdin.write(`${JSON.stringify(options)}\n`);
  return child;
}

function send(child, message) {
  if (child.stdin.writable) child.stdin.write(`${JSON.stringify(message)}\n`);
}

function notifyError(message) {
  const error = message instanceof Error ? message : new Error(message);
  if (events.listenerCount('error')) events.emit('error', error);
  else process.stderr.write(`[rustmon] ${error.message}\n`);
}

function splitFilters(options) {
  const key = options.settings ? 'settings' : 'overrides';
  const input = options[key];
  const ignored = input?.watchOptions?.ignored;
  if (ignored === undefined) return { options, filters: [] };
  const list = Array.isArray(ignored) ? ignored : [ignored];
  const filters = list.filter((rule) => typeof rule === 'function' || rule instanceof RegExp);
  if (!filters.length) return { options, filters };
  return {
    filters,
    options: {
      ...options,
      filters: true,
      [key]: {
        ...input,
        watchOptions: { ...input.watchOptions, ignored: list.filter((rule) => typeof rule === 'string') },
      },
    },
  };
}

function open(options) {
  const prepared = splitFilters(options);
  const run = { options, filters: prepared.filters, streams: new Map(), muted: false, callbacks: [] };
  let child;
  try {
    child = bridge(
      prepared.options,
      (message) => handle(run, message),
      (code) => close(run, code),
    );
  } catch (error) {
    queueMicrotask(() => {
      notifyError(error);
      if (options.cli && cliClose) {
        const callback = cliClose;
        cliClose = undefined;
        callback(1);
      }
    });
    return;
  }
  run.child = child;
  current = run;
  if (!options.cli) {
    run.interrupt = () => send(child, { type: 'quit', data: 130 });
    run.terminate = () => send(child, { type: 'quit', data: 143 });
    process.on('SIGINT', run.interrupt);
    process.on('SIGTERM', run.terminate);
  }
  for (const command of pendingCommands) send(child, command);
  pendingCommands = [];
}

function closeStreams(run) {
  for (const [stdout, stderr] of run.streams.values()) {
    stdout.end();
    stderr.end();
  }
  run.streams.clear();
}

function close(run, code) {
  detachInput(run);
  if (run.interrupt) process.off('SIGINT', run.interrupt);
  if (run.terminate) process.off('SIGTERM', run.terminate);
  closeStreams(run);
  if (current !== run) return;
  current = undefined;
  config.run = false;
  if (!run.muted && (run.quit || code !== 0)) events.emit('exit', code ?? undefined);
  for (const callback of run.callbacks) callback();
  if (pending && !current) {
    const options = pending;
    pending = undefined;
    open(options);
  }
  if (!pending && !current && cliClose) {
    const callback = cliClose;
    cliClose = undefined;
    callback(code);
  }
}

function handle(run, { type, data, id, handle }) {
  if (run.muted || current !== run) return;
  switch (type) {
    case 'config:update':
      Object.assign(config, data);
      if (run.filters.length) {
        const source = run.options.settings || run.options.overrides;
        config.options.watchOptions.ignored = source.watchOptions.ignored;
      }
      attachInput(run);
      events.emit(type, config);
      break;
    case 'start':
      run.appReady = true;
      config.run = data.config.run;
      config.lastStarted = data.config.lastStarted;
      if (config.options.stdout === false) {
        closeStreams(run);
        const stdout = new PassThrough();
        const stderr = new PassThrough();
        run.streams.set(data.pid, [stdout, stderr]);
        rustmon.stdout = stdout;
        rustmon.stderr = stderr;
      }
      events.emit(type);
      break;
    case 'stdout':
    case 'stderr': {
      const bytes = Buffer.from(data);
      const pipes = run.streams.get(id);
      if (pipes) pipes[type === 'stdout' ? 0 : 1].write(bytes);
      else if (config.options.stdout !== false) process[type].write(bytes);
      events.emit(type, bytes);
      break;
    }
    case 'stream:end': {
      const pipes = run.streams.get(id);
      if (pipes) pipes[data === 'stdout' ? 0 : 1].end();
      return;
    }
    case 'message:handle':
      events.emit('message', data, handle);
      if (run.options.cli && process.send) process.send({ type: 'message', data }, handle, () => {});
      return;
    case 'message:advanced': {
      let value;
      try {
        value = deserialize(Buffer.from(data, 'base64'));
      } catch (error) {
        notifyError(error);
        return;
      }
      events.emit('message', value);
      if (run.options.cli && process.send) process.send({ type: 'message', data: value }, () => {});
      return;
    }
    case 'watch:filter': {
      const accepted = [];
      data.paths.forEach((file, index) => {
        try {
          const ignored = run.filters.some((filter) => {
            if (typeof filter === 'function') {
              const stat = filter.length > 1 ? statSync(file, { throwIfNoEntry: false }) : undefined;
              return filter(file, stat);
            }
            filter.lastIndex = 0;
            return filter.test(file);
          });
          if (!ignored) accepted.push(index);
        } catch (error) {
          notifyError(error);
          accepted.push(index);
        }
      });
      send(run.child, { type: 'watch:filtered', data: { id: data.id, accepted } });
      return;
    }
    case 'log':
      events.emit(type, data);
      if (run.options.cli) process.stderr.write(`${process.stderr.isTTY ? data.colour : `[rustmon] ${data.message}`}\n`);
      break;
    case 'quit':
      run.appReady = false;
      run.quit = true;
      config.run = false;
      events.emit(type, data ?? undefined);
      break;
    case 'error':
      notifyError(data);
      break;
    case 'readable':
      events.emit(type);
      break;
    case 'crash':
      run.appReady = false;
      events.emit(type);
      break;
    case 'exit':
    case 'restart':
      run.appReady = false;
      events.emit(type, data ?? undefined);
      break;
    default:
      events.emit(type, data ?? undefined);
  }
  if (run.options.cli && process.send) {
    process.send({ type, data }, () => {});
  }
}

function attachInput(run) {
  run.onData = (chunk) => {
    const bytes = Buffer.from(chunk);
    const key = config.options.restartable;
    if (config.options.stdin !== false && key &&
        bytes.toString().trim().toLowerCase() === key) {
      send(run.child, 'restart');
    } else {
      send(run.child, { type: 'stdin', data: [...bytes] });
    }
  };
  run.onEof = () => send(run.child, 'stdin:eof');
  if (process.stdin.readableEnded) run.onEof();
  else {
    process.stdin.on('data', run.onData);
    process.stdin.once('end', run.onEof);
  }
}

function detachInput(run) {
  if (!run.onData) return;
  process.stdin.off('data', run.onData);
  process.stdin.off('end', run.onEof);
  if (process.stdin.listenerCount('data') === 0) process.stdin.pause();
}

function schedule(options) {
  lastRequest = options;
  if (!current) {
    open(options);
  } else {
    pending = options;
    current.muted = true;
    detachInput(current);
    send(current.child, 'quit');
  }
}

function command(message) {
  if (pending) pendingCommands.push(message);
  else if (current) send(current.child, message);
}

function rustmon(settings) {
  events.emit('boot');
  schedule(request(settings));
  return rustmon;
}

for (const method of ['on', 'addListener', 'once', 'off', 'removeListener', 'removeAllListeners']) {
  rustmon[method] = (...args) => {
    events[method](...args);
    return rustmon;
  };
}

rustmon.emit = (type, data) => {
  switch (type) {
    case 'message':
      if (config.options.serialization === 'advanced' || current?.options.settings?.serialization === 'advanced') {
        command({ type: 'message:advanced', data: serialize(data).toString('base64') });
      } else command({ type, data });
      break;
    case 'reset':
      rustmon.reset();
      break;
    case 'restart':
    case 'quit':
      command({ type, data });
      if (!current && type === 'quit') events.emit(type, data);
      break;
    case 'config:update':
      if (data && typeof data === 'object') {
        const previous = lastRequest || { settings: {} };
        const patch = data.options || data;
        const next = previous.argv
          ? { argv: previous.argv, overrides: patch }
          : { settings: { ...previous.settings, ...patch } };
        schedule({ ...next, cli: previous.cli });
      } else if (lastRequest) schedule(lastRequest);
      break;
    default:
      if (current) command({ type, data });
      else events.emit(type, data);
  }
  return rustmon;
};

rustmon.restart = () => rustmon.emit('restart');
rustmon.send = (data, handle) => {
  if (handle === undefined) return rustmon.emit('message', data);
  if (!current?.appReady || !current.child.connected || config.options.serialization === 'advanced'
      || config.options.spawn || config.command?.raw?.executable !== 'node') {
    notifyError('Sending a Node handle needs a running Unix app with JSON IPC');
  } else {
    current.child.send(data, handle, (error) => {
      if (error) notifyError(error);
    });
  }
  return rustmon;
};
rustmon.reset = (callback) => {
  events.emit('reset');
  pending = undefined;
  lastRequest = undefined;
  pendingCommands = [];
  events.removeAllListeners();
  for (const key of Object.keys(config)) {
    if (key !== 'load' && key !== 'reset') delete config[key];
  }
  Object.assign(config, initialConfig());
  rustmon.stdout = undefined;
  rustmon.stderr = undefined;
  if (current) {
    current.muted = true;
    detachInput(current);
    if (typeof callback === 'function') current.callbacks.push(callback);
    send(current.child, 'quit');
  } else if (typeof callback === 'function') queueMicrotask(callback);
  return rustmon;
};

config.load = (settings, callback) => {
  let snapshot;
  bridge(
    { ...splitFilters(request(settings)).options, resolve: true },
    ({ type, data }) => {
      if (type === 'config:update') snapshot = data;
      if (type === 'error') notifyError(data);
    },
    (code) => {
      if (code === 0 && snapshot && typeof callback === 'function') {
        callback({ ...snapshot, load: config.load, reset: config.reset });
      }
    },
  );
};
config.reset = rustmon.reset;
rustmon.config = config;
rustmon._cli = (argv, onClose) => {
  cliClose = onClose;
  schedule({ argv, cli: true });
};

module.exports = rustmon;
