#!/usr/bin/env node
'use strict';

const { spawn } = require('node:child_process');
const { findBinary } = require('./native.cjs');
const argv = process.argv.slice(2);

function report(error) {
  process.stderr.write(`[rustmon] ${error.message}\n`);
  process.exitCode = 1;
}

try {
  if (process.send) {
    const rustmon = require('../index.cjs');
    rustmon.once('config:update', ({ options }) => {
      require('./update.cjs')(argv, options);
    });
    const handler = (message, handle) => {
      if (handle && message?.type === 'message') rustmon.send(message.data, handle);
      else if (typeof message === 'string') rustmon.emit(message);
      else if (message && typeof message.type === 'string') rustmon.emit(message.type, message.data);
    };
    const disconnect = () => rustmon.emit('quit');
    process.on('message', handler);
    process.on('disconnect', disconnect);
    process.on('SIGINT', disconnect);
    process.on('SIGTERM', disconnect);
    rustmon._cli(argv, (code) => {
      process.off('message', handler);
      process.off('disconnect', disconnect);
      if (process.connected) process.disconnect();
      process.exitCode = code ?? 1;
    });
  } else {
    const child = spawn(findBinary(), argv, { stdio: 'inherit' });
    if (process.env.RUSTMON_UPDATE_URL) {
      require('../index.cjs').config.load(argv, ({ options }) => require('./update.cjs')(argv, options));
    }
    const forwardTerm = () => child.kill('SIGTERM');
    // The attached Rust process receives console Ctrl+C directly.
    const interrupt = () => {};
    process.on('SIGTERM', forwardTerm);
    process.on('SIGINT', interrupt);
    child.once('error', report);
    child.once('close', (code, signal) => {
      process.off('SIGTERM', forwardTerm);
      process.off('SIGINT', interrupt);
      process.exitCode = code ?? (signal === 'SIGINT' ? 130 : 1);
    });
  }
} catch (error) {
  report(error);
  if (process.connected) process.disconnect();
}
