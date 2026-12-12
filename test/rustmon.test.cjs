'use strict';

const assert = require('node:assert/strict');
const { spawn, fork } = require('node:child_process');
const { mkdtemp, realpath, writeFile, mkdir, rm } = require('node:fs/promises');
const { tmpdir } = require('node:os');
const path = require('node:path');
const { once } = require('node:events');
const test = require('node:test');
const rustmon = require('..');
const { findBinary } = require('../bin/native.cjs');

async function fixture(t, script) {
  const cwd = await realpath(await mkdtemp(path.join(tmpdir(), 'rustmon-test-')));
  t.after(async () => {
    await stopModule();
    await rm(cwd, { recursive: true, force: true });
  });
  await writeFile(path.join(cwd, 'app.js'), script);
  return cwd;
}

function next(source, event, accept = () => true) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      source.removeListener(event, listener);
      reject(new Error(`Timed out waiting for ${event}`));
    }, 5000);
    function listener(...args) {
      if (!accept(...args)) return;
      clearTimeout(timer);
      source.removeListener(event, listener);
      resolve(args);
    }
    source.on(event, listener);
  });
}

function stopModule() {
  return new Promise((resolve) => rustmon.reset(resolve));
}

test('require supports config, streams, custom events, app IPC, restart and quit', async (t) => {
  const cwd = await fixture(t, `
    process.send({ ready: true, args: process.argv.slice(2) });
    process.on('message', value => console.error('reply:' + value));
    console.log('child output');
    setInterval(() => {}, 1000);
  `);

  const configured = next(rustmon, 'config:update');
  const started = next(rustmon, 'start');
  const readable = next(rustmon, 'readable');
  const connected = next(rustmon, 'message');
  const output = next(rustmon, 'stdout');
  rustmon({ cwd, script: 'app.js', stdout: false, args: ['value with spaces'] });
  const [config] = await configured;
  assert.equal(config.options.stdout, false);
  await started;
  await readable;
  assert.equal(typeof rustmon.stdout.read, 'function');
  const [message] = await connected;
  assert.deepEqual(message, { ready: true, args: ['value with spaces'] });
  const [stdout] = await output;
  assert.equal(stdout.toString(), 'child output\n');
  const stderr = next(rustmon, 'stderr');
  rustmon.send('ping');
  assert.equal((await stderr)[0].toString(), 'reply:ping\n');

  const arbitrary = next(rustmon, 'custom');
  rustmon.emit('custom', { hello: 'world' });
  assert.deepEqual((await arbitrary)[0], { hello: 'world' });

  const restarted = next(rustmon, 'restart');
  const nextStart = next(rustmon, 'start');
  rustmon.restart();
  assert.deepEqual((await restarted)[0], []);
  await nextStart;

  const quit = next(rustmon, 'quit');
  const exit = next(rustmon, 'exit');
  rustmon.emit('quit');
  await quit;
  await exit;
  assert.equal(rustmon.config.run, false);
});

test('accepts command strings and reloads module settings', async (t) => {
  const cwd = await fixture(t, `
    process.send({ value: process.env.TEST_RUSTMON, args: process.argv.slice(2) });
    setInterval(() => {}, 1000);
  `);
  const first = next(rustmon, 'message');
  rustmon(`--cwd "${cwd}" app.js -- "two words"`);
  assert.deepEqual((await first)[0], { args: ['two words'] });

  const second = next(rustmon, 'message');
  rustmon.emit('config:update', { env: { TEST_RUSTMON: 'updated' } });
  assert.deepEqual((await second)[0], { value: 'updated', args: ['two words'] });

  const config = await new Promise((resolve) => rustmon.config.load({
    cwd, script: 'app.js', ext: 'js,json',
  }, resolve));
  assert.equal(config.options.ext, 'js,json');
});

test('npm CLI wrapper exposes Node child-process IPC commands and events', async (t) => {
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  const app = fork(path.join(__dirname, '../bin/rustmon.cjs'), ['app.js'], { cwd, silent: true });
  app.stdout.resume();
  app.stderr.resume();
  t.after(() => { if (app.connected) app.send('quit'); });
  await next(app, 'message', (event) => event.type === 'start');
  const restarted = next(app, 'message', (event) => event.type === 'restart');
  const started = next(app, 'message', (event) => event.type === 'start');
  app.send('restart');
  await restarted;
  await started;
  const changed = next(app, 'message', (event) => event.type === 'config:update');
  const changedStart = next(app, 'message', (event) => event.type === 'start');
  app.send({ type: 'config:update', data: { ext: 'js,txt' } });
  assert.equal((await changed)[0].data.options.ext, 'js,txt');
  await changedStart;
  const ended = once(app, 'exit');
  app.send('quit');
  assert.equal((await ended)[0], 0);
});

test('native executable accepts default Node JSON IPC on Unix', {
  skip: process.platform === 'win32',
}, async (t) => {
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  const app = spawn(findBinary(), ['app.js'], { cwd, stdio: ['ignore', 'ignore', 'ignore', 'ipc'] });
  t.after(() => { if (app.connected) app.send('quit'); });
  await next(app, 'message', (event) => event.type === 'start');
  const restarted = next(app, 'message', (event) => event.type === 'restart');
  app.send('restart');
  await restarted;
  const update = next(app, 'message', (event) => event.type === 'config:update');
  app.send({ type: 'config:update', data: { ext: 'js,txt' } });
  assert.equal((await update)[0].data.options.ext, 'js,txt');
  const ended = once(app, 'exit');
  app.send('quit');
  assert.equal((await ended)[0], 0);
});

test('watchOptions applies polling, depth, ignored globs and write stability', async (t) => {
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  await mkdir(path.join(cwd, 'nested'));
  const started = next(rustmon, 'start');
  rustmon({
    cwd,
    script: 'app.js',
    watchOptions: {
      usePolling: true,
      interval: 20,
      depth: 0,
      ignored: '**/*.spec.js',
      awaitWriteFinish: { stabilityThreshold: 100 },
    },
  });
  await started;
  const restart = next(rustmon, 'restart');
  await writeFile(path.join(cwd, 'nested', 'file.js'), '');
  await writeFile(path.join(cwd, 'ignore.spec.js'), '');
  await writeFile(path.join(cwd, 'track.js'), '');
  const [files] = await restart;
  assert.deepEqual(files, [path.join(cwd, 'track.js')]);
});

test('Node fork relay exposes messages from its forked app', async (t) => {
  const cwd = await fixture(t, `
    process.send('ready', () => process.disconnect());
  `);
  const relay = path.join(__dirname, '../src/process/node-fork.cjs');
  const processChild = spawn(process.execPath, ['-e', require('node:fs').readFileSync(relay, 'utf8'), '--', './app.js'], {
    cwd, stdio: ['pipe', 'pipe', 'pipe'],
  });
  const exited = once(processChild, 'exit');
  processChild.stderr.resume();
  const io = require('node:readline').createInterface({ input: processChild.stdout });
  await next(io, 'line', (line) => JSON.parse(line).data === 'ready');
  assert.equal((await exited)[0], 0);
});

test('module watch options accept regex and predicate ignore rules', async (t) => {
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  const started = next(rustmon, 'start');
  rustmon({
    cwd,
    script: 'app.js',
    delay: 100,
    watchOptions: {
      ignored: [/\.spec\.js$/, (file, stats) => file.endsWith('temporary.js') && stats?.isFile()],
    },
  });
  await started;
  const restart = next(rustmon, 'restart');
  await writeFile(path.join(cwd, 'skip.spec.js'), '');
  await writeFile(path.join(cwd, 'temporary.js'), '');
  await writeFile(path.join(cwd, 'track.js'), '');
  assert.deepEqual((await restart)[0], [path.join(cwd, 'track.js')]);
});

test('module advanced IPC round-trips BigInt, Buffer and Map', async (t) => {
  const cwd = await fixture(t, `
    process.on('message', value => process.send(value));
    process.send({ ready: true });
  `);
  const ready = next(rustmon, 'message', (value) => value.ready);
  rustmon({ cwd, script: 'app.js', serialization: 'advanced' });
  await ready;
  const value = new Map([[2n ** 63n, Buffer.from([0, 13, 255])]]);
  const got = next(rustmon, 'message', (data) => data instanceof Map);
  rustmon.send(value);
  assert.deepEqual((await got)[0], value);
});

test('watch rules cover recursive *, explicit filenames and extension filtering', async (t) => {
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  const dir = path.join(cwd, 'public', 'nested');
  const configDir = path.join(cwd, 'config', 'local');
  await mkdir(dir, { recursive: true });
  await mkdir(configDir, { recursive: true });
  const watched = next(rustmon, 'watching', (file) => path.basename(file) === 'app.js');
  const started = next(rustmon, 'start');
  rustmon({
    cwd,
    script: 'app.js',
    watch: ['*.js', 'config/*/settings.json'],
    ignore: ['public/*'],
    ext: 'js',
    delay: 100,
  });
  await watched;
  await started;
  const changed = next(rustmon, 'restart');
  await writeFile(path.join(dir, 'ignore.js'), '');
  await writeFile(path.join(configDir, 'settings.json'), '{}');
  assert.deepEqual((await changed)[0], [path.join(configDir, 'settings.json')]);
});

test('atomic replacements coalesce and incomplete new files are discarded', async (t) => {
  const { unlink, rename } = require('node:fs/promises');
  const { setTimeout: wait } = require('node:timers/promises');
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  const stable = path.join(cwd, 'stable.js');
  const partial = path.join(cwd, 'partial.js');
  await writeFile(stable, '// first');
  const started = next(rustmon, 'start');
  rustmon({
    cwd,
    script: 'app.js',
    watchOptions: { atomic: 250, awaitWriteFinish: { stabilityThreshold: 220, pollInterval: 20 } },
  });
  await started;
  const results = [];
  rustmon.on('restart', (files) => results.push(files));
  await writeFile(partial, '// incomplete');
  await wait(75);
  await unlink(partial);
  await unlink(stable);
  await wait(75);
  const tmp = path.join(cwd, 'replacement.tmp');
  await writeFile(tmp, '// replacement');
  const changed = next(rustmon, 'restart');
  await rename(tmp, stable);
  assert.deepEqual((await changed)[0], [stable]);
  await wait(300);
  assert.deepEqual(results, [[stable]]);
});

test('native executable accepts advanced Node IPC on Unix', {
  skip: process.platform === 'win32',
}, async (t) => {
  const cwd = await fixture(t, `
    process.on('message', value => process.send(value));
    process.send('ready');
  `);
  await writeFile(path.join(cwd, 'rustmon.json'), JSON.stringify({ serialization: 'advanced' }));
  const child = spawn(findBinary(), ['app.js'], {
    cwd, stdio: ['ignore', 'ignore', 'ignore', 'ipc'], serialization: 'advanced',
  });
  await next(child, 'message', (event) => event.type === 'message' && event.data === 'ready');
  const echoed = next(child, 'message', (event) => event.type === 'message' && event.data instanceof Set);
  child.send({ type: 'message', data: new Set([1n, 2n]) });
  assert.deepEqual((await echoed)[0].data, new Set([1n, 2n]));
  const ended = once(child, 'exit');
  child.send('quit');
  assert.equal((await ended)[0], 0);
});

test('SIGINT on the module host shuts down the app and emits quit', {
  skip: process.platform === 'win32',
}, async (t) => {
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  const started = next(rustmon, 'start');
  rustmon({ cwd, script: 'app.js' });
  await started;
  const quit = next(rustmon, 'quit');
  const exit = next(rustmon, 'exit');
  process.kill(process.pid, 'SIGINT');
  assert.equal((await quit)[0], 130);
  await exit;
});

test('Node module transfers a listening server handle in JSON IPC', {
  skip: process.platform === 'win32',
}, async (t) => {
  const { createServer, Server } = require('node:net');
  const server = createServer();
  try {
    const listening = once(server, 'listening');
    server.listen(0, '127.0.0.1');
    await listening;
  } catch (error) {
    if (!['EPERM', 'EACCES'].includes(error.code)) throw error;
    t.skip('the runner does not allow opening local sockets');
    return;
  }
  t.after(() => new Promise((resolve) => server.close(resolve)));
  const cwd = await fixture(t, `
    process.on('message', (data, handle) => {
      process.send({ ...data, port: handle.address().port }, handle);
    });
    process.send('ready');
  `);
  const ready = next(rustmon, 'message', (data) => data === 'ready');
  rustmon({ cwd, script: 'app.js' });
  await ready;
  const response = next(rustmon, 'message', (data) => data?.token === 'test');
  rustmon.send({ token: 'test' }, server);
  const [data, handle] = await response;
  assert.ok(handle instanceof Server);
  assert.equal(data.port, server.address().port);
  await new Promise((resolve) => handle.close(resolve));
});

test('CoffeeScript groups Node flags and preserves application arguments', async (t) => {
  const cwd = await fixture(t, '');
  await writeFile(path.join(cwd, 'work.coffee'), '');
  const child = spawn(findBinary(), [
    '--dump', '--inspect', '--stack-trace-limit=20', 'work.coffee', '--', '--port', '3000',
  ], { cwd, stdio: ['ignore', 'pipe', 'inherit'] });
  const output = [];
  child.stdout.on('data', (chunk) => output.push(chunk));
  assert.equal((await once(child, 'close'))[0], 0);
  const config = JSON.parse(Buffer.concat(output));
  assert.equal(config.options.execOptions.exec, 'coffee');
  assert.deepEqual(config.command.raw.args, [
    '--nodejs', '--inspect --stack-trace-limit=20', 'work.coffee', '--port', '3000',
  ]);
});

test('boot fires on invocation and reset fires on reset, like nodemon', async (t) => {
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  const order = [];
  rustmon.once('boot', () => order.push('boot'));
  const started = next(rustmon, 'start');
  rustmon.once('start', () => order.push('start'));
  rustmon({ cwd, script: 'app.js' });
  await started;
  assert.deepEqual(order, ['boot', 'start']);
  const resetSeen = next(rustmon, 'reset');
  await new Promise((resolve) => rustmon.reset(resolve));
  await resetSeen;
  const resetAgain = next(rustmon, 'reset');
  rustmon.emit('reset');
  await resetAgain;
});

test('rustmon.json and rustmonConfig are read', async (t) => {
  const cwd = await fixture(t, 'setInterval(() => {}, 1000)');
  await writeFile(path.join(cwd, 'rustmon.json'),
    JSON.stringify({ env: { LEGACY_SOURCE: 'rustmon.json' } }));
  const dump = async () => {
    const child = spawn(findBinary(), ['--dump', 'app.js'],
      { cwd, stdio: ['ignore', 'pipe', 'inherit'] });
    const output = [];
    child.stdout.on('data', (chunk) => output.push(chunk));
    assert.equal((await once(child, 'close'))[0], 0);
    return JSON.parse(Buffer.concat(output));
  };
  assert.equal((await dump()).options.env.LEGACY_SOURCE, 'rustmon.json');
  await rm(path.join(cwd, 'rustmon.json'));
  await writeFile(path.join(cwd, 'package.json'),
    JSON.stringify({ rustmonConfig: { env: { LEGACY_SOURCE: 'rustmonConfig' } } }));
  assert.equal((await dump()).options.env.LEGACY_SOURCE, 'rustmonConfig');
});
