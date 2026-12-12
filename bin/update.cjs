'use strict';

const { get } = require('node:https');
const { readFile, writeFile, mkdir } = require('node:fs/promises');
const { join } = require('node:path');
const { homedir } = require('node:os');
const { version } = require('../package.json');

const day = 24 * 60 * 60 * 1000;
const defaultEndpoint =
  'https://raw.githubusercontent.com/rudythe-dev/rustmon/main/update.json';

function latest(endpoint) {
  return new Promise((resolve, reject) => {
    const request = get(endpoint, { headers: { accept: 'application/json' } }, (response) => {
      if (response.statusCode !== 200) {
        response.resume();
        return reject(new Error('Rustmon release endpoint did not return success'));
      }
      let text = '';
      response.setEncoding('utf8');
      response.on('data', (chunk) => {
        text += chunk;
        if (text.length > 65536) {
          request.destroy(new Error('Rustmon release response is too large'));
        }
      });
      response.once('error', reject);
      response.once('end', () => {
        try {
          const release = JSON.parse(text);
          resolve(release.version || release['dist-tags']?.latest ||
            release.tag_name?.replace(/^v/, ''));
        } catch (error) {
          reject(error);
        }
      });
    });
    request.once('error', reject);
    request.setTimeout(1500, () => request.destroy(new Error('Rustmon release check timed out')));
    request.once('socket', (socket) => socket.unref());
  });
}

function newer(candidate) {
  if (typeof candidate !== 'string' || !/^\d+\.\d+\.\d+$/.test(candidate)) return false;
  const actual = version.split('.').map(Number);
  const remote = candidate.split('.').map(Number);
  const firstDifference = remote.findIndex((part, index) => part !== actual[index]);
  return firstDifference !== -1 && remote[firstDifference] > actual[firstDifference];
}

async function notify(argv, options = {}) {
  const endpoint = process.env.RUSTMON_UPDATE_URL || defaultEndpoint;
  if (process.env.CI || !process.stderr.isTTY || options.noUpdateNotifier ||
      options.quiet || argv.some((arg) => ['--no-update-notifier', '--quiet', '-q', '--help',
        '-h', '-?', '--version', '-v', '--dump'].includes(arg))) return;
  try {
    const cache = join(process.env.XDG_CACHE_HOME || join(homedir(), '.cache'), 'rustmon');
    const file = join(cache, 'release.json');
    let current;
    try {
      current = JSON.parse(await readFile(file, 'utf8'));
    } catch {
      current = undefined;
    }
    if (!current || current.endpoint !== endpoint || Date.now() - current.checked >= day) {
      current = { endpoint, checked: Date.now(), version: await latest(endpoint) };
      await mkdir(cache, { recursive: true });
      await writeFile(file, JSON.stringify(current));
    }
    if (newer(current.version)) {
      process.stderr.write(`[rustmon] Version ${current.version} is available (installed ${version}).\n`);
    }
  } catch {
    // Update checks never interrupt the watcher.
  }
}

module.exports = notify;
