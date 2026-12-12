'use strict';

const { spawn } = require('node:child_process');
const { createInterface } = require('node:readline');
const { serialize, deserialize } = require('node:v8');

const [native, ...argv] = process.argv.slice(1);
const child = spawn(native, ['--rustmon-ipc'], { stdio: ['pipe', 'pipe', 'inherit'] });
const output = createInterface({ input: child.stdout });
let key;
let advanced = false;

function send(message) {
  if (child.stdin.writable) child.stdin.write(`${JSON.stringify(message)}\n`);
}

function publish(type, data) {
  if (process.connected) process.send({ type, data }, () => {});
}

function command(message) {
  if (advanced && message?.type === 'message') {
    send({ type: 'message:advanced', data: serialize(message.data).toString('base64') });
  } else send(message);
}

function quit() {
  send('quit');
}

function stdin(chunk) {
  const data = Buffer.from(chunk);
  if (key && data.toString().trim().toLowerCase() === key) send('restart');
  else send({ type: 'stdin', data: [...data] });
}

output.on('line', (line) => {
  const { type, data } = JSON.parse(line);
  if (type === 'config:update') {
    key = data.options.stdin === false ? undefined : data.options.restartable;
    advanced = data.options.serialization === 'advanced';
  }
  if (type === 'stdout' || type === 'stderr') process[type].write(Buffer.from(data));
  if (type === 'log') {
    process.stderr.write(`${process.stderr.isTTY ? data.colour : `[rustmon] ${data.message}`}\n`);
  }
  if (type === 'message:advanced') {
    publish('message', deserialize(Buffer.from(data, 'base64')));
  } else if (type !== 'stream:end') publish(type, data);
});

child.stdin.on('error', () => {});
child.once('error', (error) => publish('error', error.message));
child.once('close', (code) => {
  process.stdin.off('data', stdin);
  if (process.stdin.listenerCount('data') === 0) process.stdin.pause();
  process.off('message', command);
  process.off('disconnect', quit);
  if (process.connected) process.disconnect();
  process.exitCode = code ?? 1;
});
process.on('message', command);
process.on('disconnect', quit);
process.on('SIGTERM', quit);
process.on('SIGINT', quit);
process.stdin.on('data', stdin);
process.stdin.once('end', () => send('stdin:eof'));
send({ argv });
