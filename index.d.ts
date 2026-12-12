/// <reference types="node" />
import type { Readable } from 'node:stream';
import type { Stats } from 'node:fs';
import type { SendHandle } from 'node:child_process';

declare function rustmon(settings?: string | string[] | rustmon.Settings): typeof rustmon;

declare namespace rustmon {
  type IgnoreRule = string | RegExp | ((path: string, stats?: Stats) => boolean);

  interface WatchOptions {
    usePolling?: boolean;
    interval?: number;
    binaryInterval?: number;
    ignorePermissionErrors?: boolean;
    depth?: number;
    cwd?: string;
    disableGlobbing?: boolean;
    persistent?: boolean;
    ignored?: IgnoreRule | IgnoreRule[];
    followSymlinks?: boolean;
    ignoreInitial?: boolean;
    atomic?: boolean | number;
    awaitWriteFinish?: boolean | { stabilityThreshold?: number; pollInterval?: number };
  }

  interface Settings {
    script?: string;
    scriptPosition?: number;
    args?: string[];
    exec?: string | string[];
    execArgs?: string[];
    nodeArgs?: string[];
    execMap?: Record<string, string>;
    watch?: string | string[] | false;
    ignore?: string | string[];
    ignoreRoot?: string | string[];
    watchOptions?: WatchOptions;
    ext?: string;
    cwd?: string;
    configFile?: string;
    execOptions?: {
      script?: string | null;
      exec: string;
      ext: string;
      args: string[];
      execArgs: string[];
      scriptPosition: number;
    };
    monitor?: string[];
    delay?: number;
    env?: Record<string, string | boolean | number>;
    events?: Record<string, string | string[]>;
    restartable?: string | false;
    stdin?: boolean;
    stdout?: boolean;
    legacyWatch?: boolean;
    pollingInterval?: number;
    runOnChangeOnly?: boolean;
    exitCrash?: boolean;
    quiet?: boolean;
    verbose?: boolean;
    colours?: boolean;
    spawn?: boolean;
    serialization?: 'json' | 'advanced';
    signal?: string;
    noUpdateNotifier?: boolean;
    dump?: boolean;
    version?: boolean;
    help?: boolean | string;
  }

  interface Config {
    options: Settings;
    required: boolean;
    run: boolean;
    system: { cwd: string };
    dirs: string[];
    timeout: number;
    lastStarted: number;
    loaded: string[];
    signal?: string;
    command?: { raw: { executable: string; args: string[] }; string: string };
    load(settings: Settings | string | string[], ready: (config: Config) => void): void;
    reset(callback?: () => void): typeof rustmon;
  }

  interface Log {
    type: 'detail' | 'log' | 'status' | 'error' | 'fail';
    message: string;
    colour: string;
  }

  interface Events {
    boot: [];
    reset: [];
    start: [];
    crash: [];
    exit: [code?: number];
    quit: [code?: number];
    restart: [files: string[]];
    'config:update': [config: Config];
    watching: [file: string];
    'watch:ready': [];
    log: [entry: Log];
    readable: [];
    stdout: [chunk: Buffer];
    stderr: [chunk: Buffer];
    message: [message: unknown, handle?: SendHandle];
    error: [error: Error];
  }

  type Listener<Event extends string> =
    (...args: Event extends keyof Events ? Events[Event] : [data?: unknown]) => void;

  function on<Event extends string>(event: Event, listener: Listener<Event>): typeof rustmon;
  function addListener<Event extends string>(event: Event, listener: Listener<Event>): typeof rustmon;
  function once<Event extends string>(event: Event, listener: Listener<Event>): typeof rustmon;
  function off<Event extends string>(event: Event, listener: Listener<Event>): typeof rustmon;
  function removeListener<Event extends string>(event: Event, listener: Listener<Event>): typeof rustmon;
  function removeAllListeners(event?: string): typeof rustmon;
  function emit(event: string, data?: unknown): typeof rustmon;
  function restart(): typeof rustmon;
  function reset(callback?: () => void): typeof rustmon;
  function send(message: unknown, handle?: SendHandle): typeof rustmon;

  const config: Config;
  let stdout: Readable | undefined;
  let stderr: Readable | undefined;
}

export = rustmon;
