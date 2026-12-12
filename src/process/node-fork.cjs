'use strict';

const { fork } = require('node:child_process');
const { createInterface } = require('node:readline');
const { writeSync } = require('node:fs');
const { serialize, deserialize } = require('node:v8');

const [script, ...args] = process.argv.slice(1);
const advanced = process.env.RUSTMON_NODE_SERIALIZATION === 'advanced';
delete process.env.RUSTMON_NODE_SERIALIZATION;
const child = fork(script, args, {
  execArgv: [],
  stdio: ['pipe', 'pipe', 'pipe', 'ipc'],
  windowsHide: true,
  serialization: advanced ? 'advanced' : 'json',
});
const input = createInterface({ input: process.stdin });

function write(type, data) {
  const bytes = Buffer.from(`${JSON.stringify({ type, data })}\n`);
  for (let offset = 0; offset < bytes.length;) {
    offset += writeSync(1, bytes, offset, bytes.length - offset);
  }
}

child.stdout.on('data', (data) => write('stdout', [...data]));
child.stderr.on('data', (data) => write('stderr', [...data]));
child.on('message', (data) => {
  if (advanced) write('message:advanced', serialize(data).toString('base64'));
  else write('message', data);
});
child.stdin.on('error', () => {});
child.on('error', (error) => write('stderr', [...Buffer.from(`${error.message}\n`)]));
child.once('close', (code, signal) => {
  input.close();
  process.stdin.pause();
  process.exitCode = code ?? (signal === 'SIGINT' ? 130 : 1);
});
input.on('line', (line) => {
  const { type, data } = JSON.parse(line);
  if (type === 'message' && child.connected) child.send(data, () => {});
  if (type === 'message:advanced' && child.connected) {
    child.send(deserialize(Buffer.from(data, 'base64')), () => {});
  }
  if (type === 'stdin' && child.stdin.writable) child.stdin.write(Buffer.from(data));
  if (type === 'stdin:eof') child.stdin.end();
});
input.on('close', () => {
  child.stdin.end();
});

for (const signal of ['SIGINT', 'SIGTERM', 'SIGBREAK']) {
  process.on(signal, () => child.kill(signal === 'SIGBREAK' ? 'SIGTERM' : signal));
}
